use std::{collections::BTreeSet, time::Duration};

use nara_app::AppExitRequests;
use nara_ecs::{Local, MessageReader, NonSendMut, Res};

use super::{GamepadDevices, GamepadRoute, MAX_DEVICES, NativeGamepads};
use crate::{
    GamepadRumble, InputEdge, InputEdgeKind, InputFrame, InputSeatId, InputWindowEvent,
    InputWindowId,
};

pub(super) fn apply_native_rumble(
    mut mixer: nara_ecs::ResMut<crate::HapticsMixer>,
    devices: Res<GamepadDevices>,
    frame: Res<InputFrame>,
    exit: Res<AppExitRequests>,
    mut focus: Local<RumbleFocus>,
    mut messages: MessageReader<GamepadRumble>,
) {
    use crate::{HapticCommand as Command, HapticRequest, HapticSourceId, HapticTarget};
    focus.observe(frame.edges());
    if mixer.suppressed() {
        messages.clear();
        return;
    }
    if exit.requested().is_some() {
        mixer.submit(Command::StopAll);
        messages.clear();
        return;
    }
    let devices = devices.connected();
    let pending = pending_requests(
        devices.iter().map(|d| (d.id(), d.route().map(|r| r.seat))),
        messages.read().copied(),
    );
    for (device, request) in devices.iter().zip(pending) {
        let target = HapticTarget::Device(device.id());
        if !focus.permits(device.route, device.emitted_route) || request == Some(Request::Stop) {
            mixer.submit(Command::StopTarget(target));
        } else if let Some(Request::Play(pulse)) = request {
            mixer.submit(Command::Play(HapticRequest {
                source: HapticSourceId(0),
                priority: 100,
                target,
                strong: pulse.strong,
                weak: pulse.weak,
                duration: pulse.duration,
            }));
        }
    }
}
/// One coalescing stop slot per connected device, independent of seat assignment.
#[derive(Default, Debug)]
pub(super) struct PendingStop(bool);
impl PendingStop {
    pub(super) fn request(&mut self) {
        self.0 = true;
    }
    pub(super) fn take_live(&mut self, suppressed: bool) -> bool {
        !suppressed && std::mem::take(&mut self.0)
    }
}

pub(super) fn dispatch(
    native: NonSendMut<NativeGamepads>,
    mut devices: nara_ecs::ResMut<GamepadDevices>,
    mixer: Res<crate::HapticsMixer>,
) {
    let mut native = native.0.borrow_mut();
    let Some(backend) = native.backend.as_mut() else {
        return;
    };
    for d in &mut devices.devices {
        if d.pending_stop.take_live(mixer.frame_suppressed()) {
            backend.stop_rumble(d);
        }
        dispatch_device(&mixer, d.id(), |submission| match submission {
            Some(GamepadRumble::Pulse {
                strong,
                weak,
                duration,
                ..
            }) => backend.update_rumble(
                d,
                Some(Pulse {
                    strong,
                    weak,
                    duration,
                }),
            ),
            Some(_) => backend.stop_rumble(d),
            None => backend.update_rumble(d, None),
        });
    }
}
fn dispatch_device(
    mixer: &crate::HapticsMixer,
    id: u64,
    mut dispatch: impl FnMut(Option<GamepadRumble>),
) {
    if mixer.frame_suppressed() {
        return;
    }
    let submission = mixer.submissions().iter().find(|s| match s {
        GamepadRumble::Pulse { gamepad, .. } | GamepadRumble::Stop { gamepad } => {
            *gamepad == Some(id)
        }
        GamepadRumble::PulseForSeat { .. } => false,
    });
    dispatch(submission.copied());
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

impl Request {
    fn pulse(strong: f32, weak: f32, duration: Duration) -> Self {
        if duration.is_zero() || (strong == 0.0 && weak == 0.0) {
            Self::Stop
        } else {
            Self::Play(Pulse {
                strong,
                weak,
                duration,
            })
        }
    }
}

#[derive(Clone, Copy)]
enum Target {
    Controllers(Option<u64>),
    Seat(InputSeatId),
}

impl Target {
    fn includes(self, id: u64, seat: Option<InputSeatId>) -> bool {
        match self {
            Self::Controllers(target) => target.is_none_or(|target| target == id),
            Self::Seat(target) => seat == Some(target),
        }
    }
}

fn pending_requests(
    connected: impl ExactSizeIterator<Item = (u64, Option<InputSeatId>)> + Clone,
    requests: impl Iterator<Item = GamepadRumble>,
) -> impl Iterator<Item = Option<Request>> {
    let count = connected.len();
    let mut pending = [None; MAX_DEVICES];
    // Keep the latest command per device so gameplay bursts produce bounded native work.
    for message in requests {
        let (target, request) = match message.normalized() {
            GamepadRumble::Pulse {
                gamepad,
                strong,
                weak,
                duration,
            } => (
                Target::Controllers(gamepad),
                Request::pulse(strong, weak, duration),
            ),
            GamepadRumble::PulseForSeat {
                seat,
                strong,
                weak,
                duration,
            } => (Target::Seat(seat), Request::pulse(strong, weak, duration)),
            GamepadRumble::Stop { gamepad } => (Target::Controllers(gamepad), Request::Stop),
        };
        for ((id, seat), entry) in connected.clone().zip(&mut pending) {
            if target.includes(id, seat) {
                *entry = Some(request);
            }
        }
    }
    pending.into_iter().take(count)
}

#[derive(Default)]
pub(super) struct RumbleFocus {
    suspended: bool,
    suspended_this_frame: bool,
    blocked: BTreeSet<InputWindowId>,
    lost_this_frame: BTreeSet<InputWindowId>,
}

impl RumbleFocus {
    fn observe(&mut self, edges: &[InputEdge]) {
        self.lost_this_frame.clear();
        self.suspended_this_frame = false;
        for edge in edges {
            match edge.kind {
                InputEdgeKind::Window(InputWindowEvent::Focused(true)) => {
                    self.suspended = false;
                    self.blocked.remove(&edge.window);
                }
                InputEdgeKind::Window(InputWindowEvent::ApplicationSuspended) => {
                    self.suspended = true;
                    self.suspended_this_frame = true;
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
        !self.suspended
            && !self.suspended_this_frame
            && route == emitted
            && route.is_some_and(|route| {
                !self.blocked.contains(&route.window)
                    && !self.lost_this_frame.contains(&route.window)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MAX_GAMEPAD_RUMBLE_DURATION;

    #[test]
    fn suppressed_reroutes_coalesce_until_first_live_dispatch() {
        let mut pending = PendingStop::default();
        let mut mixer = crate::HapticsMixer::default();
        mixer.set_speculative(true);
        for seat in 1..20 {
            mixer.route_device(
                1,
                1,
                InputSeatId::new(seat),
                crate::HapticCapability::Available,
            );
            mixer.disconnect(1, 1);
            pending.request();
            mixer.finish_frame();
            assert!(!pending.take_live(mixer.frame_suppressed()));
        }
        mixer.set_speculative(false);
        mixer.end_replay_fence();
        mixer.finish_frame();
        assert!(pending.take_live(mixer.frame_suppressed()));
        assert!(!pending.take_live(false));
    }
    #[test]
    fn replay_defers_hardware_stop_until_the_first_live_dispatch() {
        use crate::{
            HapticCapability, HapticCommand, HapticRequest, HapticSourceId, HapticTarget,
            HapticsMixer,
        };
        let mut mixer = HapticsMixer::default();
        mixer.route_device(1, 1, InputSeatId::PRIMARY, HapticCapability::Available);
        let mut recorded = Vec::new();
        let mut tick = |m: &mut HapticsMixer| {
            m.finish_frame();
            dispatch_device(m, 1, |command| recorded.push(command));
        };
        assert!(mixer.submit(HapticCommand::Play(HapticRequest {
            target: HapticTarget::Device(1),
            source: HapticSourceId(2),
            priority: 1,
            strong: 1.,
            weak: 0.,
            duration: Duration::from_secs(1)
        })));
        tick(&mut mixer);
        mixer.set_speculative(true);
        tick(&mut mixer);
        tick(&mut mixer);
        mixer.set_speculative(false);
        mixer.end_replay_fence();
        tick(&mut mixer);
        tick(&mut mixer);
        assert!(matches!(
            recorded.as_slice(),
            [
                Some(GamepadRumble::Pulse { .. }),
                Some(GamepadRumble::Stop { gamepad: Some(1) }),
                None
            ]
        ));
    }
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
            pending_requests(
                [(1, None), (2, None), (3, None)].into_iter(),
                requests.into_iter()
            )
            .eq([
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
            pending_requests(
                [(1, None), (2, None), (3, None)].into_iter(),
                requests.into_iter()
            )
            .eq([Some(Request::Stop); 3])
        );
    }

    #[test]
    fn seat_requests_target_the_current_routes_and_respect_later_commands() {
        let primary = InputSeatId::PRIMARY;
        let other = InputSeatId::new(2);
        let duration = Duration::from_millis(75);
        let pulse = GamepadRumble::request_for_seat(other, 0.25, 0.75, duration);
        let play = Some(Request::Play(Pulse {
            strong: 0.25,
            weak: 0.75,
            duration,
        }));
        let devices = [
            (1, Some(primary)),
            (2, Some(other)),
            (3, None),
            (4, Some(other)),
        ];
        assert!(
            pending_requests(devices.into_iter(), [pulse].into_iter()).eq([None, play, None, play])
        );
        assert!(
            pending_requests(
                devices.into_iter(),
                [pulse, GamepadRumble::Stop { gamepad: Some(2) }].into_iter()
            )
            .eq([None, Some(Request::Stop), None, play])
        );
        let devices = [(1, Some(other)), (2, Some(primary)), (3, None)];
        assert!(pending_requests(devices.into_iter(), [pulse].into_iter()).eq([play, None, None]));
        let absent = GamepadRumble::request_for_seat(InputSeatId::new(3), 1.0, 1.0, duration);
        assert!(pending_requests(devices.into_iter(), [absent].into_iter()).eq([None; 3]));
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
        focus.observe(&[edge(InputWindowEvent::ApplicationSuspended)]);
        assert!(!permitted(&focus, other));
        focus.observe(&[edge(InputWindowEvent::Focused(true))]);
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
