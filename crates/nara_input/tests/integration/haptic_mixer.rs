use nara_input::*;
use std::time::Duration;
const A: InputSeatId = InputSeatId::PRIMARY;
fn mixer() -> HapticsMixer {
    let mut m = HapticsMixer::default();
    m.route_device(7, 1, A, HapticCapability::Available);
    m
}
fn play(id: u64, p: u8, s: f32, w: f32, ms: u64) -> HapticCommand {
    HapticCommand::Play(HapticRequest {
        target: HapticTarget::Seat(A),
        source: HapticSourceId(id),
        priority: p,
        strong: s,
        weak: w,
        duration: Duration::from_millis(ms),
    })
}
fn pulse(strong: f32, weak: f32, ms: u64) -> GamepadRumble {
    GamepadRumble::Pulse {
        gamepad: Some(7),
        strong,
        weak,
        duration: Duration::from_millis(ms),
    }
}
const STOP: GamepadRumble = GamepadRumble::Stop { gamepad: Some(7) };
#[test]
fn priority_expiry_and_channel_max() {
    let mut m = mixer();
    m.submit(play(1, 60, 0.2, 0.4, 200));
    assert_eq!(m.finish_frame(), [pulse(0.2, 0.4, 200)]);
    m.begin_frame(Duration::from_millis(50));
    m.submit(play(2, 180, 0.9, 0.1, 80));
    m.submit(play(3, 180, 0.3, 0.6, 80));
    assert_eq!(m.finish_frame(), [pulse(0.9, 0.6, 80)]);
    m.begin_frame(Duration::from_millis(130));
    assert_eq!(m.finish_frame(), [pulse(0.2, 0.4, 70)]);
    m.begin_frame(Duration::from_millis(200));
    assert_eq!(m.finish_frame(), [STOP]);
    assert!(m.finish_frame().is_empty());
}
#[test]
fn disable_fencing_and_source_stop() {
    let mut m = mixer();
    m.set_preferences(
        A,
        HapticPreferences {
            enabled: true,
            intensity: 0.5,
        },
    );
    m.submit(play(1, 1, 1., 0., 10));
    m.submit(play(2, 2, 0., 1., 10));
    m.submit(HapticCommand::StopSource {
        target: HapticTarget::Device(7),
        source: HapticSourceId(2),
    });
    assert_eq!(m.finish_frame(), [pulse(0.5, 0., 10)]);
    m.set_preferences(
        A,
        HapticPreferences {
            enabled: false,
            intensity: 1.,
        },
    );
    assert!(!m.submit(play(1, 1, 1., 1., 10)));
    assert_eq!(m.finish_frame(), [STOP]);
    m.set_preferences(A, Default::default());
    m.submit(play(1, 1, 1., 0., 10));
    assert!(m.disconnect(7, 1));
    m.route_device(7, 2, A, HapticCapability::Available);
    assert!(!m.disconnect(7, 1));
    assert!(m.finish_frame().is_empty());
    m.submit(play(1, 1, 1., 0., 10));
    m.route_device(7, 2, InputSeatId::new(2), HapticCapability::Available);
    assert!(m.finish_frame().is_empty());
    m.route_device(7, 3, A, HapticCapability::Unsupported);
    assert!(!m.submit(play(1, 1, 1., 1., 10)));
}
#[test]
fn bounded_storm_cannot_drop_stop() {
    let mut m = mixer();
    m.submit(play(0, 1, 1., 1., 10));
    m.finish_frame();
    for n in 0..256 {
        assert!(m.submit(play(n, 1, 1., 1., 10)));
    }
    assert!(!m.submit(play(258, 2, 1., 1., 10)));
    assert_eq!(m.active_sources(7), 32);
    assert!(m.submit(HapticCommand::StopAll));
    assert_eq!(m.finish_frame(), [STOP]);
    assert!(m.finish_frame().is_empty());
}
