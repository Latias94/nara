use super::*;
use GamepadAxis::{LeftStickX, LeftStickY};

#[test]
fn stick_enters_and_leaves_diagonals_with_hysteresis() {
    let mut stick = Stick::default();
    assert!(stick.update(LeftStickX, 0.8));
    assert_eq!(stick.direction, Some(NavDirection::Right));
    assert!(!stick.update(LeftStickY, 0.35));
    assert!(stick.update(LeftStickY, 0.5));
    assert_eq!(stick.direction, Some(NavDirection::UpRight));
    assert!(!stick.update(LeftStickY, 0.3));
    assert!(stick.update(LeftStickY, 0.2));
    assert_eq!(stick.direction, Some(NavDirection::Right));
    assert!(stick.update(LeftStickY, -0.6));
    assert_eq!(stick.direction, Some(NavDirection::DownRight));
    assert!(stick.update(LeftStickX, -0.8));
    assert_eq!(stick.direction, Some(NavDirection::DownLeft));
}
