use super::*;
use crate::{WindowId, WindowInputLifecycle};

#[test]
fn capture_loss_allows_synchronous_cursor_release() {
    let mut lifecycle = WindowInputLifecycle::new(WindowId::PRIMARY);
    lifecycle.set_focused(true);
    let token = lifecycle.begin_capture().unwrap();
    for cancelled in [false, true] {
        let state = RefCell::new(PointerLockState::default());
        let mut delivered = None;
        PointerLockState::dispatch_capture_loss(&state, token, cancelled, false, |lost| {
            state.borrow_mut().release();
            delivered = Some(lost);
        });
        assert_eq!(delivered, Some(token));
    }
}
