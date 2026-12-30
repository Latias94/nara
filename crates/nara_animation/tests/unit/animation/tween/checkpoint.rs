use super::*;

#[test]
fn fixed_equality_ignores_frame_tweens_and_signed_zero() {
    let tween = |clock| Tween2d {
        core: TweenCore::new(Duration::from_secs(1), Easing::Linear),
        clock,
    };
    let mut saved = Tweens::new().with_2d(tween(SimClock::Fixed));
    saved.slots[0].core.speed = 0.0;
    let mut current = saved.clone().with_2d(tween(SimClock::Virtual));
    current.slots[0].core.speed = -0.0;
    current.slots[1].core.elapsed = Duration::from_millis(50);
    assert!(current.same_fixed_state(&saved));
    current.slots[0].core.elapsed = Duration::from_millis(1);
    assert!(!current.same_fixed_state(&saved));
    current.restore(&saved);
    assert!(current.same_fixed_state(&saved));
    assert_eq!(current.slots[1].core.elapsed, Duration::from_millis(50));
}
