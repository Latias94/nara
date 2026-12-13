//! A seeded in-memory link driven by an explicit virtual tick clock.

use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    num::NonZeroUsize,
    rc::Rc,
};

use nara_core::DeterministicRng;

use crate::{
    NetError, NetTick,
    protocol::cap,
    transport::{NetChannel, NetTransport, TransportPacket},
};

#[derive(Clone, Copy, Debug)]
pub struct SimulatedNetworkConfig {
    pub latency_ticks: u32,
    pub jitter_ticks: u32,
    pub drop_probability: f32,
    pub reorder_probability: f32,
    pub reorder_delay_ticks: u32,
    pub duplicate_probability: f32,
    pub max_queued_packets: NonZeroUsize,
}

impl Default for SimulatedNetworkConfig {
    fn default() -> Self {
        Self {
            latency_ticks: 1,
            jitter_ticks: 0,
            drop_probability: 0.0,
            reorder_probability: 0.0,
            reorder_delay_ticks: 1,
            duplicate_probability: 0.0,
            max_queued_packets: NonZeroUsize::new(4096).unwrap(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SimulatedNetworkStats {
    pub dropped: u64,
    pub delayed_for_reordering: u64,
    pub duplicated: u64,
    pub discarded_by_sequencer: u64,
    pub delivered: u64,
}

pub struct SimulatedNetwork(Rc<RefCell<Network>>);

/// Endpoint of a simulated pair. A transport adapter can use the same queue API as the link.
pub struct SimulatedLink {
    side: usize,
    network: Rc<RefCell<Network>>,
}

struct Network {
    now: NetTick,
    config: SimulatedNetworkConfig,
    rng: DeterministicRng,
    serial: u64,
    endpoints: [Endpoint; 2],
    flight: BTreeMap<(NetTick, u64), Delivery>,
    stats: SimulatedNetworkStats,
}

#[derive(Default)]
struct Endpoint {
    next_unreliable: u64,
    received_unreliable: Option<u64>,
    last_reliable_delivery: NetTick,
    inbox: VecDeque<TransportPacket>,
}

struct Delivery {
    destination: usize,
    unreliable_sequence: Option<u64>,
    packet: TransportPacket,
}

impl SimulatedNetwork {
    /// Creates a full-duplex pair. Reliable delivery keeps its order and models a lost attempt
    /// as one extra round trip before effective retransmission. Unreliable packets can be lost,
    /// duplicated, or overtaken before the receiver's per-channel sequencer.
    pub fn pair(
        config: SimulatedNetworkConfig,
        seed: u64,
    ) -> Result<(Self, SimulatedLink, SimulatedLink), NetError> {
        if [
            config.drop_probability,
            config.reorder_probability,
            config.duplicate_probability,
        ]
        .into_iter()
        .any(|chance| !(0.0..=1.0).contains(&chance))
        {
            return Err(NetError::InvalidConfig(
                "link probabilities must be in [0, 1]",
            ));
        }
        let network = Rc::new(RefCell::new(Network {
            now: NetTick(0),
            config,
            rng: DeterministicRng::from_seed(seed),
            serial: 0,
            endpoints: Default::default(),
            flight: BTreeMap::new(),
            stats: Default::default(),
        }));
        let link = |side| SimulatedLink {
            network: network.clone(),
            side,
        };
        Ok((Self(network.clone()), link(0), link(1)))
    }

    pub fn now(&self) -> NetTick {
        self.0.borrow().now
    }

    pub fn stats(&self) -> SimulatedNetworkStats {
        self.0.borrow().stats
    }

    pub fn advance_to(&mut self, tick: NetTick) -> Result<(), NetError> {
        let mut net = self.0.borrow_mut();
        if tick < net.now {
            return Err(NetError::StalePacket {
                received: tick,
                current: net.now,
            });
        }
        net.now = tick;
        while net
            .flight
            .first_key_value()
            .is_some_and(|(&(at, _), _)| at <= tick)
        {
            let (_, delivery) = net.flight.pop_first().unwrap();
            let endpoint = &mut net.endpoints[delivery.destination];
            if let Some(sequence) = delivery.unreliable_sequence {
                if endpoint
                    .received_unreliable
                    .is_some_and(|received| sequence <= received)
                {
                    net.stats.discarded_by_sequencer += 1;
                    continue;
                }
                endpoint.received_unreliable = Some(sequence);
            }
            endpoint.inbox.push_back(delivery.packet);
            net.stats.delivered += 1;
        }
        Ok(())
    }
}

impl NetTransport for SimulatedLink {
    fn send(&mut self, packet: TransportPacket) -> Result<(), NetError> {
        self.network.borrow_mut().send(self.side, packet)
    }

    fn recv(&mut self) -> Option<TransportPacket> {
        self.network.borrow_mut().endpoints[self.side]
            .inbox
            .pop_front()
    }
}

impl Network {
    fn send(&mut self, side: usize, packet: TransportPacket) -> Result<(), NetError> {
        let config = self.config;
        let reliable = packet.channel == NetChannel::ReliableOrdered;
        let mut rng = self.rng;
        let dropped = rng.chance(config.drop_probability);
        let duplicate = !reliable && !dropped && rng.chance(config.duplicate_probability);
        let reordered = !reliable && !dropped && rng.chance(config.reorder_probability);
        let copies = if reliable || !dropped {
            1 + usize::from(duplicate)
        } else {
            0
        };
        let queued = self.flight.len()
            + self
                .endpoints
                .iter()
                .map(|end| end.inbox.len())
                .sum::<usize>();
        cap(
            "queued simulated packets",
            queued.saturating_add(copies),
            config.max_queued_packets.get(),
        )?;
        let next_serial = self
            .serial
            .checked_add(copies as u64)
            .ok_or(NetError::InvalidConfig(
                "simulated packet sequence overflow",
            ))?;
        let jitter = u64::from(config.jitter_ticks);
        let offset = rng.next_u64() % (jitter * 2 + 1);
        let mut delay = (u64::from(config.latency_ticks) + offset).saturating_sub(jitter);
        if reordered {
            delay += u64::from(config.reorder_delay_ticks);
        }
        if reliable && dropped {
            delay += 2 * u64::from(config.latency_ticks).max(1);
        }
        let mut arrival = NetTick(self.now.0.saturating_add(delay));
        let endpoint = &mut self.endpoints[side];
        let sequence = if reliable {
            arrival = arrival.max(endpoint.last_reliable_delivery);
            endpoint.last_reliable_delivery = arrival;
            None
        } else {
            let sequence = endpoint.next_unreliable;
            endpoint.next_unreliable = sequence.checked_add(1).ok_or(NetError::InvalidConfig(
                "unreliable packet sequence overflow",
            ))?;
            Some(sequence)
        };
        self.rng = rng;
        self.stats.dropped += u64::from(dropped);
        self.stats.duplicated += u64::from(duplicate);
        self.stats.delayed_for_reordering += u64::from(reordered);
        if duplicate {
            self.flight.insert(
                (NetTick(arrival.0.saturating_add(1)), self.serial + 1),
                Delivery {
                    destination: 1 - side,
                    unreliable_sequence: sequence,
                    packet: packet.clone(),
                },
            );
        }
        if copies != 0 {
            self.flight.insert(
                (arrival, self.serial),
                Delivery {
                    destination: 1 - side,
                    unreliable_sequence: sequence,
                    packet,
                },
            );
        }
        self.serial = next_serial;
        Ok(())
    }
}
