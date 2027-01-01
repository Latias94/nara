use std::sync::mpsc::{self, Receiver, SyncSender};

use super::{DevChannelFrame, TOPIC_BRIDGE, TOPIC_CONTROL, TOPIC_SESSION_RPC, TOPIC_TELEMETRY};

const CONTROL_CAPACITY: usize = 8;
pub(super) const RPC_CAPACITY: usize = 16;
const DATA_CAPACITY: usize = 16;
const TELEMETRY_CAPACITY: usize = 1;
pub(super) const ORDER_CAPACITY: usize =
    CONTROL_CAPACITY + 2 * RPC_CAPACITY + DATA_CAPACITY + TELEMETRY_CAPACITY;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Lane {
    Control,
    Rpc,
    Reply,
    Telemetry,
    Data,
}

impl Lane {
    pub(super) fn for_frame(frame: &DevChannelFrame) -> Self {
        match frame.topic.as_str() {
            TOPIC_CONTROL => Self::Control,
            TOPIC_SESSION_RPC | TOPIC_BRIDGE | super::DETAIL_TOPIC => match frame.kind {
                super::DevFrameKind::Ack => Self::Reply,
                super::DevFrameKind::Request => Self::Rpc,
                super::DevFrameKind::Event => Self::Data,
            },
            TOPIC_TELEMETRY => Self::Telemetry,
            _ => Self::Data,
        }
    }

    pub(super) const fn blocks_reader_when_full(self) -> bool {
        matches!(self, Self::Control)
    }
}

pub(super) struct Lanes<T> {
    control: T,
    rpc: T,
    reply: T,
    telemetry: T,
    data: T,
}

impl<T> Lanes<T> {
    pub(super) fn get(&self, lane: Lane) -> &T {
        match lane {
            Lane::Control => &self.control,
            Lane::Rpc => &self.rpc,
            Lane::Reply => &self.reply,
            Lane::Telemetry => &self.telemetry,
            Lane::Data => &self.data,
        }
    }
}

impl<T> Lanes<Receiver<T>> {
    pub(super) fn try_recv(&self) -> Option<T> {
        self.control
            .try_recv()
            .or_else(|_| self.reply.try_recv())
            .or_else(|_| self.rpc.try_recv())
            .or_else(|_| self.telemetry.try_recv())
            .or_else(|_| self.data.try_recv())
            .ok()
    }
}

pub(super) fn channels<T>() -> (Lanes<SyncSender<T>>, Lanes<Receiver<T>>) {
    let (control, recv_control) = mpsc::sync_channel(CONTROL_CAPACITY);
    let (reply, recv_reply) = mpsc::sync_channel(RPC_CAPACITY);
    let (rpc, recv_rpc) = mpsc::sync_channel(RPC_CAPACITY);
    let (telemetry, recv_telemetry) = mpsc::sync_channel(TELEMETRY_CAPACITY);
    let (data, recv_data) = mpsc::sync_channel(DATA_CAPACITY);
    (
        Lanes {
            control,
            rpc,
            reply,
            telemetry,
            data,
        },
        Lanes {
            control: recv_control,
            rpc: recv_rpc,
            reply: recv_reply,
            telemetry: recv_telemetry,
            data: recv_data,
        },
    )
}
