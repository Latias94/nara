use std::{collections::BTreeSet, time::Duration};

use nara_app::AppExitRequests;
use nara_ecs::{Local, NonSendMut, Res, bevy_ecs::message::MessageReader};

use super::{GamepadDevice, GamepadDevices, GamepadRoute, MAX_DEVICES, NativeGamepads};
use crate::{GamepadRumble, InputEdge, InputEdgeKind, InputFrame, InputWindowEvent, InputWindowId};

pub(super) fn apply_native_rumble(
    native: NonSendMut<NativeGamepads>,
    devices: Res<GamepadDevices>,
    frame: Res<InputFrame>,
    exit: Res<AppExitRequests>,
    mut focus: Local<RumbleFocus>,
    mut messages: MessageReader<GamepadRumble>,
) {
    let mut native = native.0.borrow_mut();
    let Some(backend) = native.backend.as_mut() else {
        messages.clear();
        return;
    };
    focus.observe(frame.edges());
    if exit.requested().is_some() {
        backend.stop_all_rumble();
        messages.clear();
        return;
    }

    let devices = devices.connected();
    let pending = pending_requests(
        devices.iter().map(GamepadDevice::id),
        messages.read().copied(),
    );
    for (device, request) in devices.iter().zip(pending) {
        let permitted =
            device.supports_rumble() && focus.permits(device.route, device.emitted_route);
        match (permitted, request) {
            (false, _) | (_, Some(Request::Stop)) => backend.stop_rumble(device),
            (true, Some(Request::Play(pulse))) => backend.update_rumble(device, Some(pulse)),
            (true, None) => backend.update_rumble(device, None),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Pulse {
    pub(super) strong: f32,
    pub(super) weak: f32,
    pub(super) duration: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Request {
    Play(Pulse),
    Stop,
}

fn pending_requests(
    connected: impl ExactSizeIterator<Item = u64>,
    requests: impl Iterator<Item = GamepadRumble>,
) -> impl Iterator<Item = Option<Request>> {
    let count = connected.len();
    let mut pending = [(0, None); MAX_DEVICES];
    let targets = &mut pending[..count];
    for (entry, id) in targets.iter_mut().zip(connected) {
        entry.0 = id;
    }
    // Keep the latest command per device so gameplay bursts produce bounded native work.
    for message in requests {
        let (target, request) = match message.normalized() {
            GamepadRumble::Pulse {
                gamepad,
                strong,
                weak,
                duration,
            } if !duration.is_zero() && (strong > 0.0 || weak > 0.0) => (
                gamepad,
                Request::Play(Pulse {
                    strong,
                    weak,
                    duration,
                }),
            ),
            GamepadRumble::Pulse { gamepad, .. } | GamepadRumble::Stop { gamepad } => {
                (gamepad, Request::Stop)
            }
        };
        if let Some(id) = target {
            if let Some(entry) = targets.iter_mut().find(|entry| entry.0 == id) {
                entry.1 = Some(request);
            }
        } else {
            for entry in &mut *targets {
                entry.1 = Some(request);
            }
        }
    }
    pending.into_iter().take(count).map(|(_, request)| request)
}

#[derive(Default)]
pub(super) struct RumbleFocus {
    blocked: BTreeSet<InputWindowId>,
    lost_this_frame: BTreeSet<InputWindowId>,
}

impl RumbleFocus {
    fn observe(&mut self, edges: &[InputEdge]) {
        self.lost_this_frame.clear();
        for edge in edges {
            match edge.kind {
                InputEdgeKind::Window(InputWindowEvent::Focused(true)) => {
                    self.blocked.remove(&edge.window);
                }
                InputEdgeKind::Window(
                    InputWindowEvent::Focused(false)
                    | InputWindowEvent::CloseRequested
                    | InputWindowEvent::SurfaceRetired,
                ) => {
                    self.blocked.insert(edge.window);
                    self.lost_this_frame.insert(edge.window);
                }
                _ => (),
            }
        }
    }

    fn permits(&self, route: Option<GamepadRoute>, emitted: Option<GamepadRoute>) -> bool {
        route == emitted
            && route.is_some_and(|route| {
                !self.blocked.contains(&route.window)
                    && !self.lost_this_frame.contains(&route.window)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{InputSeatId, MAX_GAMEPAD_RUMBLE_DURATION};

    #[test]
    fn rumble_uses_the_latest_command_for_each_connected_target() {
        let pulse = |gamepad, duration| GamepadRumble::Pulse {
            gamepad,
            strong: 0.5,
            weak: 1.5,
            duration,
        };
        let requests = [
            pulse(None, Duration::MAX),
            GamepadRumble::Stop { gamepad: Some(2) },
            pulse(Some(3), Duration::ZERO),
            pulse(Some(9), Duration::from_millis(10)),
        ];
        assert!(
            pending_requests([1, 2, 3].into_iter(), requests.into_iter()).eq([
                Some(Request::Play(Pulse {
                    strong: 0.5,
                    weak: 1.0,
                    duration: MAX_GAMEPAD_RUMBLE_DURATION,
                })),
                Some(Request::Stop),
                Some(Request::Stop),
            ])
        );

        let requests = [requests[0], GamepadRumble::Stop { gamepad: None }];
        assert!(
            pending_requests([1, 2, 3].into_iter(), requests.into_iter())
                .eq([Some(Request::Stop); 3])
        );
    }

    #[test]
    fn rumble_stays_suppressed_after_window_loss_until_a_fresh_focused_frame() {
        let window = InputWindowId::PRIMARY;
        let other = InputWindowId::new(2);
        let route = |window| Some(GamepadRoute::new(window, InputSeatId::PRIMARY));
        let permitted = |focus: &RumbleFocus, window| focus.permits(route(window), route(window));
        let edge =
            |event| InputEdge::new(window, InputSeatId::PRIMARY, InputEdgeKind::Window(event));
        let mut focus = RumbleFocus::default();
        assert!(permitted(&focus, window));
        focus.observe(&[edge(InputWindowEvent::Focused(false))]);
        assert!(!permitted(&focus, window));
        assert!(permitted(&focus, other));
        focus.observe(&[]);
        assert!(!permitted(&focus, window));
        focus.observe(&[
            edge(InputWindowEvent::CloseRequested),
            edge(InputWindowEvent::Focused(true)),
        ]);
        assert!(!permitted(&focus, window));
        focus.observe(&[]);
        assert!(permitted(&focus, window));
        focus.observe(&[edge(InputWindowEvent::SurfaceRetired)]);
        focus.observe(&[]);
        assert!(!permitted(&focus, window));
    }

    #[test]
    fn rumble_waits_until_the_native_poll_emits_the_new_assignment() {
        let window = InputWindowId::PRIMARY;
        let old = Some(GamepadRoute::new(window, InputSeatId::PRIMARY));
        let new = Some(GamepadRoute::new(window, InputSeatId::new(2)));
        let focus = RumbleFocus::default();
        assert!(focus.permits(old, old));
        assert!(!focus.permits(new, old));
        assert!(!focus.permits(None, old));
        assert!(focus.permits(new, new));
    }
}
