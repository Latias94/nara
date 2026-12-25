//! A two-peer link. Each peer owns a disjoint partition of the session seats.
use super::{RollbackSession, input_queue::next_tick};
use crate::{
    NetDecodeLimits, NetError, NetSessionId, NetTick,
    protocol::cap,
    transport::{NetChannel, NetTransport, TransportPacket},
};
use nara_input::{InputSeatId, RecordedActions};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
};

pub const ROLLBACK_WIRE_VERSION: u16 = 1;
const MAGIC: [u8; 4] = *b"NRBK";

#[derive(Serialize, Deserialize)]
struct Header {
    magic: [u8; 4],
    version: u16,
    session: NetSessionId,
    interval: NonZeroU32,
    seats: u64,
    delay: u32,
    timestep: std::time::Duration,
    ack: NetTick,
    confirmed: NetTick,
    checksum: Option<(NetTick, [u8; 32])>,
}

/// Call `submit` or `capture` once per tick, then `advance`. Pump the transport with `poll`
/// even when simulation stalls. A cumulative input ACK retires only contiguous deliveries.
/// Each poll repeats outstanding inputs in whole frames. Confirmed digest
/// samples use the transport's ordered reliable channel and never include predictions.
pub struct RollbackDriver<T> {
    transport: T,
    max_input_header: usize,
    id: NetSessionId,
    session: RollbackSession,
    local: Vec<InputSeatId>,
    remote: Vec<InputSeatId>,
    pending: BTreeMap<NetTick, Vec<u8>>,
    received: BTreeSet<NetTick>,
    ack: NetTick,
    submitted: NetTick,
    peer_confirmed: NetTick,
    sent_digest: NetTick,
    start: NetTick,
}
impl<T: NetTransport> RollbackDriver<T> {
    /// Start on both peers at the same fixed boundary with complementary seat sets and interval.
    pub fn new(
        id: NetSessionId,
        mut session: RollbackSession,
        mut local: Vec<InputSeatId>,
        interval: NonZeroU32,
        transport: T,
    ) -> Result<Self, NetError> {
        let config = session.config();
        local.sort_unstable();
        if local.is_empty()
            || local.len() >= config.seat_count as usize
            || local.windows(2).any(|pair| pair[0] == pair[1])
            || local.iter().any(|seat| seat.get() >= config.seat_count)
            || session.confirmed_through() != session.current_tick()
        {
            return Err(NetError::InvalidConfig(
                "expected a confirmed boundary and a nonempty proper seat partition",
            ));
        }
        let remote = (0..config.seat_count)
            .map(InputSeatId::new)
            .filter(|seat| !local.contains(seat))
            .collect();
        let start = session.current_tick();
        session.set_digest_interval(interval);
        let ack = NetTick(
            start
                .0
                .checked_add(config.input_delay_ticks.into())
                .ok_or(NetError::InvalidConfig("input delay overflow"))?,
        );
        let mut driver = Self {
            transport,
            max_input_header: 0,
            id,
            session,
            local,
            remote,
            pending: BTreeMap::new(),
            received: BTreeSet::new(),
            ack,
            submitted: ack,
            peer_confirmed: start,
            sent_digest: start,
            start,
        };
        // Only the cumulative watermarks can grow while a frame awaits retransmission.
        let mut header = driver.header(None);
        header.ack = NetTick(u64::MAX);
        header.confirmed = NetTick(u64::MAX);
        driver.max_input_header = postcard::to_stdvec(&header)?.len();
        Ok(driver)
    }
    /// Access the peer link for transport-specific pumping and statistics.
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }
    fn packet_limit(&self) -> usize {
        self.transport
            .max_packet_bytes()
            .min(NetDecodeLimits::default().max_packet_bytes)
    }
    pub fn session(&self) -> &RollbackSession {
        &self.session
    }
    pub fn app_mut(&mut self) -> &mut nara_app::App {
        self.session.app_mut()
    }
    pub fn take_confirmed_exit(&mut self) -> Option<(NetTick, nara_app::AppFrameOutcome)> {
        self.session.take_confirmed_exit()
    }
    pub fn peer_confirmed_through(&self) -> NetTick {
        self.peer_confirmed
    }
    pub fn acknowledged_through(&self) -> NetTick {
        self.pending
            .first_key_value()
            .map_or(self.submitted, |(tick, _)| NetTick(tick.0 - 1))
    }
    fn target(&self) -> Result<NetTick, NetError> {
        let tick = next_tick(self.submitted)?;
        if self
            .session
            .current_tick()
            .0
            .checked_add(self.session.config().input_delay_ticks.into())
            != Some(self.submitted.0)
        {
            return Err(NetError::InvalidConfig("local input already submitted"));
        }
        if self.pending.len() >= self.session.config().max_rollback_ticks as usize {
            return Err(NetError::InvalidConfig(
                "poll for remote input acknowledgments before submitting",
            ));
        }
        Ok(tick)
    }
    /// Submit the entire local partition. Absent seats explicitly submit neutral input.
    pub fn submit(&mut self, actions: RecordedActions) -> Result<NetTick, NetError> {
        let tick = self.target()?;
        actions.validate()?;
        if let Some(seat) = actions.seats().find(|seat| !self.local.contains(seat)) {
            return Err(NetError::InvalidSeat(seat));
        }
        let bytes = postcard::to_stdvec(&(tick, &actions))?;
        cap(
            "rollback input packet",
            self.max_input_header + bytes.len(),
            self.packet_limit(),
        )?;
        self.session.submit_inputs(
            self.local
                .iter()
                .map(|&seat| (seat, tick, actions.for_seat(seat))),
        )?;
        self.submitted = tick;
        self.pending.insert(tick, bytes);
        Ok(tick)
    }
    /// Capture live host actions, including virtual pulses and their continuous baselines.
    pub fn capture(&mut self) -> Result<NetTick, NetError> {
        self.target()?;
        let (_, inputs) = self.session.prepare_local_inputs(&self.local)?;
        self.submit(RecordedActions::merge_seats(inputs)?)
    }
    pub fn advance(&mut self) -> Result<nara_app::AppFrameOutcome, NetError> {
        let next = next_tick(self.session.current_tick())?;
        if next
            .0
            .checked_add(self.session.config().input_delay_ticks.into())
            != Some(self.submitted.0)
        {
            return Err(NetError::InvalidConfig(
                "submit local input before advancing",
            ));
        }
        let evicted = next
            .0
            .saturating_sub(self.session.config().max_rollback_ticks.into());
        let sample = self.sent_digest.min(self.session.verified_through());
        if evicted
            >= sample
                .0
                .saturating_add(self.session.digest_interval().get().into())
        {
            return Err(NetError::RollbackWindowExceeded {
                tick: NetTick(evicted),
                oldest: NetTick(evicted + 1),
            });
        }
        self.session.advance()
    }
    fn header(&self, checksum: Option<(NetTick, [u8; 32])>) -> Header {
        Header {
            magic: MAGIC,
            version: ROLLBACK_WIRE_VERSION,
            session: self.id,
            interval: self.session.digest_interval(),
            seats: seat_mask(&self.local),
            delay: self.session.config().input_delay_ticks,
            timestep: self.session.config().fixed_dt,
            ack: self.ack,
            confirmed: self.session.confirmed_through(),
            checksum,
        }
    }
    /// Returns the earliest corrected tick, if a prediction was rolled back.
    pub fn poll(&mut self) -> Result<Option<NetTick>, NetError> {
        let mut earliest: Option<NetTick> = None;
        while let Some(packet) = self.transport.recv() {
            if let Some(tick) = self.receive(packet)? {
                earliest = Some(earliest.map_or(tick, |t| t.min(tick)));
            }
        }
        let limit = self.packet_limit();
        let header = postcard::to_stdvec(&self.header(None))?;
        cap("rollback header", header.len(), limit)?;
        for frame in self.pending.values() {
            cap("rollback input packet", header.len() + frame.len(), limit)?;
        }
        while let Some(at) = self
            .sent_digest
            .0
            .checked_add(self.session.digest_interval().get().into())
        {
            let tick = NetTick(at);
            if tick > self.session.confirmed_through() {
                break;
            }
            let digest = self
                .session
                .digest_record(tick)
                .and_then(|r| r.confirmed)
                .ok_or(NetError::MissingBaseline(tick))?;
            let bytes = postcard::to_stdvec(&self.header(Some((tick, digest))))?;
            cap("rollback checksum", bytes.len(), limit)?;
            self.transport.send(TransportPacket {
                channel: NetChannel::ReliableOrdered,
                bytes,
            })?;
            self.sent_digest = tick;
        }
        // A sequencer can discard every packet except the last. Give the oldest
        // unacknowledged range the newest sequence number so the gap always advances.
        let header_len = header.len();
        let mut bytes = header;
        let mut oldest = None;
        for frame in self.pending.values() {
            if bytes.len() + frame.len() > limit {
                let next = bytes[..header_len].to_vec();
                let packet = TransportPacket {
                    channel: NetChannel::UnreliableSequenced,
                    bytes,
                };
                if oldest.is_none() {
                    oldest = Some(packet);
                } else {
                    self.transport.send(packet)?;
                }
                bytes = next;
            }
            bytes.extend_from_slice(frame);
        }
        self.transport.send(TransportPacket {
            channel: NetChannel::UnreliableSequenced,
            bytes,
        })?;
        if let Some(packet) = oldest {
            self.transport.send(packet)?;
        }
        Ok(earliest)
    }
    fn receive(&mut self, packet: TransportPacket) -> Result<Option<NetTick>, NetError> {
        cap(
            "rollback packet",
            packet.bytes.len(),
            NetDecodeLimits::default().max_packet_bytes,
        )?;
        let ((magic, version), _) = postcard::take_from_bytes::<([u8; 4], u16)>(&packet.bytes)?;
        if magic != MAGIC {
            return Err(NetError::Malformed("rollback magic"));
        }
        if version != ROLLBACK_WIRE_VERSION {
            return Err(NetError::ProtocolMismatch {
                received: version,
                expected: ROLLBACK_WIRE_VERSION,
            });
        }
        let (header, mut rest) = postcard::take_from_bytes::<Header>(&packet.bytes)?;
        if header.session != self.id {
            return Err(NetError::SessionMismatch {
                received: header.session,
                expected: self.id,
            });
        }
        if header.interval != self.session.digest_interval()
            || header.seats != seat_mask(&self.remote)
            || header.delay != self.session.config().input_delay_ticks
            || header.timestep != self.session.config().fixed_dt
            || header.ack > self.submitted
            || header.confirmed > header.ack
        {
            return Err(NetError::Malformed("rollback interval or watermark"));
        }
        let earliest = if let Some((tick, digest)) = header.checksum {
            if packet.channel != NetChannel::ReliableOrdered
                || !rest.is_empty()
                || tick > header.confirmed
                || tick <= self.start
                || !(tick.0 - self.start.0).is_multiple_of(u64::from(header.interval.get()))
            {
                return Err(NetError::Malformed("rollback checksum framing"));
            }
            self.session.receive_authoritative_digest(tick, digest)?;
            None
        } else {
            if packet.channel != NetChannel::UnreliableSequenced {
                return Err(NetError::Malformed("rollback input channel"));
            }
            let mut batch = Vec::new();
            let mut ticks = Vec::new();
            while !rest.is_empty() {
                let ((tick, actions), tail) =
                    postcard::take_from_bytes::<(NetTick, RecordedActions)>(rest)?;
                rest = tail;
                actions.validate()?;
                if let Some(seat) = actions.seats().find(|seat| !self.remote.contains(seat)) {
                    return Err(NetError::InvalidSeat(seat));
                }
                if tick < self.session.oldest_input_tick() {
                    continue;
                }
                cap(
                    "rollback input ticks",
                    ticks.len() + 1,
                    self.session.config().max_rollback_ticks as usize,
                )?;
                ticks.push(tick);
                batch.extend(
                    self.remote
                        .iter()
                        .map(|&seat| (seat, tick, actions.for_seat(seat))),
                );
            }
            let earliest = self.session.submit_inputs(batch)?;
            self.received
                .extend(ticks.into_iter().filter(|&t| t > self.ack));
            while let Ok(next) = next_tick(self.ack)
                && self.received.remove(&next)
            {
                self.ack = next;
            }
            earliest
        };
        self.pending.retain(|tick, _| *tick > header.ack);
        self.peer_confirmed = self.peer_confirmed.max(header.confirmed);
        Ok(earliest)
    }
}
fn seat_mask(seats: &[InputSeatId]) -> u64 {
    const {
        assert!(nara_input::MAX_SEAT_ACTION_MAPS <= 64);
    }
    seats
        .iter()
        .fold(0, |mask, seat| mask | (1_u64 << seat.get()))
}
