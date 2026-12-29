//! Native, process-wide Xcode / RenderDoc capture through wgpu.
//! Use this as the sole capture owner and observe the attached debugger's rules.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

static ACTIVE: AtomicBool = AtomicBool::new(false);

// A separate permit releases the flag even if a backend panics during start or stop.
struct Permit;

impl Permit {
    fn acquire() -> Option<Self> {
        ACTIVE
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(Self)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Release);
    }
}

/// Keep alive across both command recording and submission. A successful claim
/// does not imply that a debugger is attached. Without one wgpu can do nothing.
#[must_use = "dropping the guard ends the capture"]
pub struct ExternalCaptureGuard {
    device: wgpu::Device,
    _permit: Permit,
}

impl ExternalCaptureGuard {
    /// Returns None while another device or controller owns the process capture.
    pub fn begin(device: &wgpu::Device) -> Option<Self> {
        Some(Self::start(device, Permit::acquire()?))
    }

    fn start(device: &wgpu::Device, permit: Permit) -> Self {
        let device = device.clone();
        // SAFETY: The process-wide permit excludes nested captures. External
        // debugger integrations must leave capture control to this API.
        unsafe { device.start_graphics_debugger_capture() };
        Self {
            device,
            _permit: permit,
        }
    }
}

impl Drop for ExternalCaptureGuard {
    fn drop(&mut self) {
        // SAFETY: Construction completed one start on this exact device. The
        // non-cloneable permit remains held until stop has returned.
        unsafe { self.device.stop_graphics_debugger_capture() };
    }
}

/// Host-controlled countdown. Each requested frame has its own capture scope.
#[derive(Debug, Default, nara_ecs::Resource)]
pub struct ExternalCaptureController {
    remaining: AtomicU32,
}

impl ExternalCaptureController {
    pub fn request_next_frame(&self) {
        self.request_frames(1);
    }

    /// Replace pending requests. Zero cancels pending captures.
    pub fn request_frames(&self, count: u32) {
        self.remaining.store(count, Ordering::Release);
    }

    fn claim_frame(&self) -> Option<Permit> {
        if self.remaining.load(Ordering::Acquire) == 0 {
            return None;
        }
        let permit = Permit::acquire()?;
        self.remaining
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .ok()?;
        Some(permit)
    }

    /// A busy debugger leaves this request pending for the next frame.
    pub fn begin_frame(&self, device: &wgpu::Device) -> Option<ExternalCaptureGuard> {
        Some(ExternalCaptureGuard::start(device, self.claim_frame()?))
    }
}

#[test]
fn capture_permit_survives_contention_and_releases_on_unwind() {
    let controller = ExternalCaptureController::default();
    assert!(controller.claim_frame().is_none());
    controller.request_next_frame();
    let other = Permit::acquire().unwrap();
    assert!(controller.claim_frame().is_none());
    drop(other);
    assert!(
        std::panic::catch_unwind(|| {
            let _active = controller.claim_frame().unwrap();
            assert!(Permit::acquire().is_none());
            panic!("frame interrupted");
        })
        .is_err()
    );
    assert!(controller.claim_frame().is_none());
    controller.request_frames(2);
    let first = controller.claim_frame().unwrap();
    assert!(controller.claim_frame().is_none());
    drop(first);
    drop(controller.claim_frame().unwrap());
    assert!(controller.claim_frame().is_none());
    controller.request_next_frame();
    controller.request_frames(0);
    assert!(controller.claim_frame().is_none());
}
