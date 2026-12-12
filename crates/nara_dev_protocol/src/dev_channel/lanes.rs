use std::sync::mpsc::{self, Receiver, SyncSender};

use super::{DevChannelFrame, TOPIC_CONTROL, TOPIC_TELEMETRY};

const CONTROL_CAPACITY: usize = 8;
const DATA_CAPACITY: usize = 4;
const TELEMETRY_CAPACITY: usize = 1;
pub(super) const ORDER_CAPACITY: usize = CONTROL_CAPACITY + DATA_CAPACITY + TELEMETRY_CAPACITY;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Lane {
    Control,
    Telemetry,
    Data,
}

impl Lane {
    pub(super) fn for_frame(frame: &DevChannelFrame) -> Self {
        match frame.topic.as_str() {
            TOPIC_CONTROL => Self::Control,
            TOPIC_TELEMETRY => Self::Telemetry,
            _ => Self::Data,
        }
    }
}

pub(super) struct Lanes<T> {
    control: T,
    telemetry: T,
    data: T,
}

impl<T> Lanes<T> {
    pub(super) fn get(&self, lane: Lane) -> &T {
        match lane {
            Lane::Control => &self.control,
            Lane::Telemetry => &self.telemetry,
            Lane::Data => &self.data,
        }
    }
}

impl<T> Lanes<Receiver<T>> {
    pub(super) fn try_recv(&self) -> Option<T> {
        self.control
            .try_recv()
            .or_else(|_| self.telemetry.try_recv())
            .or_else(|_| self.data.try_recv())
            .ok()
    }
}

pub(super) fn channels<T>() -> (Lanes<SyncSender<T>>, Lanes<Receiver<T>>) {
    let (control, recv_control) = mpsc::sync_channel(CONTROL_CAPACITY);
    let (telemetry, recv_telemetry) = mpsc::sync_channel(TELEMETRY_CAPACITY);
    let (data, recv_data) = mpsc::sync_channel(DATA_CAPACITY);
    (
        Lanes {
            control,
            telemetry,
            data,
        },
        Lanes {
            control: recv_control,
            telemetry: recv_telemetry,
            data: recv_data,
        },
    )
}
