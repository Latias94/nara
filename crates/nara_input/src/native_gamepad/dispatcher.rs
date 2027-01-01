//! Collect independently of the frame delivery budget. Each device has a
//! round-robin queue of controls, split at connection boundaries.
use super::{BackendEvent, DeviceId, DeviceInfo, MAX_DEVICES};
use crate::{AxisValue, ButtonTransitionPhase, GamepadInputKind as Kind};
use std::collections::VecDeque;

const EDGE_LIMIT: usize = 32;
const CONNECTION_LIMIT: usize = MAX_DEVICES * 3;

struct Control(VecDeque<Kind>);
impl Control {
    fn matches(&self, kind: Kind) -> bool {
        match (self.0[0], kind) {
            (Kind::Axis { axis: a, .. }, Kind::Axis { axis: b, .. }) => a == b,
            (Kind::Button { button: a, .. }, Kind::Button { button: b, .. }) => a == b,
            _ => false,
        }
    }
    fn push(&mut self, kind: Kind) {
        if matches!(kind, Kind::Axis { .. }) {
            self.0.clear();
        }
        if self.0.back() == Some(&kind) {
            return;
        }
        if self.0.len() == EDGE_LIMIT {
            // Collapse one complete bounce at the tail. Preserve the oldest
            // observed edges and always converge to the latest physical state.
            self.0.truncate(EDGE_LIMIT - 2);
        }
        self.0.push_back(kind);
    }
    fn urgent(&self) -> bool {
        matches!(
            self.0[0],
            Kind::Button {
                phase: ButtonTransitionPhase::Released,
                ..
            }
        ) || matches!(self.0[0],Kind::Axis{value,..} if value==AxisValue::ZERO)
    }
}
struct Batch<D, I> {
    id: D,
    connect: Option<I>,
    controls: VecDeque<Control>,
    disconnect: bool,
}
impl<D, I> Batch<D, I> {
    fn urgent(&self) -> bool {
        self.disconnect || (self.connect.is_none() && self.controls.iter().any(Control::urgent))
    }
}
enum Change<D, I> {
    Connect(D, I),
    Input(D, Kind),
    Disconnect(D),
}
pub(super) struct Dispatcher<D = DeviceId, I = DeviceInfo> {
    devices: VecDeque<Batch<D, I>>,
    urgent_run: usize,
}
impl<D, I> Default for Dispatcher<D, I> {
    fn default() -> Self {
        Self {
            devices: VecDeque::new(),
            urgent_run: 0,
        }
    }
}
impl<D: Copy + Eq, I> Dispatcher<D, I> {
    fn collect(&mut self, event: Change<D, I>) {
        let id = match &event {
            Change::Connect(id, _) | Change::Disconnect(id) | Change::Input(id, _) => *id,
        };
        if !self.devices.iter().any(|b| b.id == id && !b.disconnect) {
            self.devices.push_back(Batch {
                id,
                connect: None,
                controls: VecDeque::new(),
                disconnect: false,
            });
        }
        let b = self.devices.iter_mut().rev().find(|b| b.id == id).unwrap();
        match event {
            Change::Connect(_, info) => b.connect = Some(info),
            Change::Disconnect(_) => {
                b.disconnect = true;
                b.controls.retain(|c| matches!(c.0[0], Kind::Button { .. }));
            }
            Change::Input(_, kind) => {
                if let Some(control) = b.controls.iter_mut().find(|c| c.matches(kind)) {
                    control.push(kind);
                } else {
                    b.controls.push_back(Control(VecDeque::from([kind])));
                }
            }
        }
    }
    fn deliver(&mut self) -> Option<Change<D, I>> {
        let prioritize = self.urgent_run < 4;
        let index = if prioritize {
            self.devices.iter().position(Batch::urgent).unwrap_or(0)
        } else {
            0
        };
        let mut batch = self.devices.remove(index)?;
        self.urgent_run = if prioritize && batch.urgent() {
            self.urgent_run + 1
        } else {
            0
        };
        let id = batch.id;
        let event = if let Some(info) = batch.connect.take() {
            Change::Connect(id, info)
        } else if !batch.controls.is_empty() {
            let i = if prioritize {
                batch.controls.iter().position(Control::urgent).unwrap_or(0)
            } else {
                0
            };
            let mut control = batch.controls.remove(i)?;
            let kind = control.0.pop_front()?;
            if !control.0.is_empty() {
                batch.controls.push_back(control);
            }
            Change::Input(id, kind)
        } else {
            return Some(Change::Disconnect(id));
        };
        if batch.disconnect || !batch.controls.is_empty() {
            if batch.disconnect {
                self.devices.insert(index, batch);
            } else {
                self.devices.push_back(batch);
            }
        }
        Some(event)
    }
}
impl Dispatcher {
    pub(super) fn collect_from(
        &mut self,
        limit: usize,
        mut next: impl FnMut() -> Option<BackendEvent>,
    ) {
        for _ in 0..limit {
            if self.devices.len() >= CONNECTION_LIMIT {
                break;
            }
            let Some(event) = next() else { break };
            self.collect(match event {
                BackendEvent::Connected(info) => Change::Connect(info.id, info),
                BackendEvent::Disconnected(id) => Change::Disconnect(id),
                BackendEvent::Input(id, kind) => Change::Input(id, kind),
                #[cfg(any(windows, target_os = "linux"))]
                BackendEvent::Skipped => continue,
            });
        }
    }
    pub(super) fn next(&mut self) -> Option<BackendEvent> {
        Some(match self.deliver()? {
            Change::Connect(_, info) => BackendEvent::Connected(info),
            Change::Disconnect(id) => BackendEvent::Disconnected(id),
            Change::Input(id, kind) => BackendEvent::Input(id, kind),
        })
    }
    pub(super) fn discard(&mut self, id: DeviceId) {
        self.devices.retain(|batch| batch.id != id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ButtonTransitionPhase::{Pressed, Released},
        GamepadAxis, GamepadButton,
    };
    fn button(phase: ButtonTransitionPhase) -> Kind {
        Kind::Button {
            button: GamepadButton::South,
            phase,
        }
    }
    #[test]
    fn budget_one_latches_release_repress_across_connect() {
        let mut d = Dispatcher::default();
        d.collect(Change::Connect(1, ()));
        d.collect(Change::Disconnect(2));
        d.collect(Change::Input(0, button(Released)));
        let first = d.deliver();
        assert!(matches!(first, Some(Change::Disconnect(2))));
        d.collect(Change::Input(0, button(Pressed)));
        let edges = std::iter::once(first)
            .chain((0..3).map(|_| d.deliver()))
            .filter_map(|e| match e {
                Some(Change::Input(0, k)) => Some(k),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(edges, [button(Released), button(Pressed)]);
    }
    #[test]
    fn native_axis_flood_rotates_controls_and_devices() {
        let mut d = Dispatcher::<u32, ()>::default();
        for axis in [GamepadAxis::LeftStickX, GamepadAxis::LeftStickY] {
            d.collect(Change::Input(
                0,
                Kind::Axis {
                    axis,
                    value: AxisValue::new(0.5).unwrap(),
                },
            ));
        }
        d.collect(Change::Input(1, button(Pressed)));
        d.collect(Change::Input(2, button(Released)));
        assert!(matches!(d.deliver(), Some(Change::Input(2, _))));
        for _ in 0..512 {
            d.collect(Change::Input(
                0,
                Kind::Axis {
                    axis: GamepadAxis::LeftStickX,
                    value: AxisValue::new(0.9).unwrap(),
                },
            ));
        }
        assert!(matches!(
            d.deliver(),
            Some(Change::Input(
                0,
                Kind::Axis {
                    axis: GamepadAxis::LeftStickX,
                    ..
                }
            ))
        ));
        assert!(matches!(d.deliver(), Some(Change::Input(1, _))));
        assert!(matches!(
            d.deliver(),
            Some(Change::Input(
                0,
                Kind::Axis {
                    axis: GamepadAxis::LeftStickY,
                    ..
                }
            ))
        ));
        assert!(d.deliver().is_none());
    }

    #[test]
    fn overflowing_one_control_preserves_front_and_converges_before_reconnect() {
        let mut d = Dispatcher::<u32, ()>::default();
        for i in 0..101 {
            d.collect(Change::Input(
                0,
                button(if i % 2 == 0 { Released } else { Pressed }),
            ));
        }
        d.collect(Change::Disconnect(0));
        d.collect(Change::Connect(0, ()));
        let mut n = 0;
        while let Some(change) = d.deliver() {
            match change {
                Change::Input(0, k) => {
                    assert_eq!(k, button(if n % 2 == 0 { Released } else { Pressed }));
                    n += 1;
                }
                Change::Disconnect(0) => break,
                _ => panic!("new connection overtook queued input"),
            }
        }
        assert!(n <= EDGE_LIMIT && n % 2 == 1);
        assert!(matches!(d.deliver(), Some(Change::Connect(0, ()))));
    }
}
