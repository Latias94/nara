use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use block2::RcBlock;
use nara_app::RuntimeCloseProgress;
use objc2::{
    AnyThread, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{Bool, NSObjectProtocol, ProtocolObject},
    sel,
};
use objc2_core_haptics::{
    CHHapticEngine, CHHapticEngineStoppedReason, CHHapticEvent, CHHapticEventParameter,
    CHHapticEventParameterIDHapticIntensity, CHHapticEventTypeHapticContinuous, CHHapticPattern,
    CHHapticPatternPlayer, CHHapticTimeImmediate,
};
use objc2_foundation::{NSArray, NSError};
use objc2_game_controller::{
    GCController, GCDeviceHaptics, GCHapticsLocality, GCHapticsLocalityAll,
    GCHapticsLocalityDefault, GCHapticsLocalityHandles, GCHapticsLocalityLeftHandle,
    GCHapticsLocalityRightHandle,
};

use super::super::rumble::Pulse;
use super::super::warn;

mod playback;
pub(super) use playback::merge_stop_progress;
use playback::{Completion, HapticOutput, MotorPulse, Playback, Request};

pub(super) struct Haptics {
    first: Motor,
    second: Option<Motor>,
    device: Retained<GCDeviceHaptics>,
    warned: bool,
}

impl Haptics {
    pub(super) fn discover(controller: &GCController) -> Option<Self> {
        match with_core_haptics(|| {
            if !controller.respondsToSelector(sel!(haptics)) {
                return Ok(None);
            }
            // SAFETY: The retained controller supports the selector and is on the main thread.
            let Some(device) = (unsafe { controller.haptics() }) else {
                return Ok(None);
            };
            if !device.respondsToSelector(sel!(createEngineWithLocality:)) {
                return Ok(None);
            }
            // SAFETY: The haptics device is retained and queried on the main thread.
            let supported = unsafe { device.supportedLocalities() };
            Ok(
                select_localities(|locality| supported.containsObject(locality.native())).map(
                    |(first, second)| Self {
                        first: Motor::new(first),
                        second: second.map(Motor::new),
                        device,
                        warned: false,
                    },
                ),
            )
        }) {
            Ok(haptics) => haptics,
            Err(error) => {
                warn(format_args!("gamepad haptics unavailable: {error}"));
                None
            }
        }
    }

    pub(super) fn update(&mut self, pulse: Option<Pulse>) {
        let now = Instant::now();
        let split = self.second.is_some();
        let first = pulse.map(|pulse| MotorPulse {
            // A shared locality addresses both actuators with the same intensity.
            intensity: if split {
                pulse.strong
            } else {
                pulse.strong.max(pulse.weak)
            },
            duration: pulse.duration,
        });
        let result = self.first.update(&self.device, first, now).and_then(|()| {
            self.second.as_mut().map_or(Ok(()), |motor| {
                let second = pulse.map(|pulse| MotorPulse {
                    intensity: pulse.weak,
                    duration: pulse.duration,
                });
                motor.update(&self.device, second, now)
            })
        });
        if let Err(error) = result {
            self.stop();
            if !std::mem::replace(&mut self.warned, true) {
                warn(format_args!("gamepad haptics failed: {error}"));
            }
        }
    }

    pub(super) fn stop(&mut self) -> RuntimeCloseProgress {
        let now = Instant::now();
        let first = self.first.stop(now);
        let second = self
            .second
            .as_mut()
            .map_or(RuntimeCloseProgress::Complete, |motor| motor.stop(now));
        merge_stop_progress(first, second)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Locality {
    Default,
    Handles,
    Left,
    Right,
    All,
}

impl Locality {
    fn native(self) -> &'static GCHapticsLocality {
        // SAFETY: These immutable Framework constants are available with GCDeviceHaptics.
        unsafe {
            match self {
                Self::Default => GCHapticsLocalityDefault,
                Self::Handles => GCHapticsLocalityHandles,
                Self::Left => GCHapticsLocalityLeftHandle,
                Self::Right => GCHapticsLocalityRightHandle,
                Self::All => GCHapticsLocalityAll,
            }
        }
    }
}

fn select_localities(supports: impl Fn(Locality) -> bool) -> Option<(Locality, Option<Locality>)> {
    use Locality::{All, Default, Handles, Left, Right};

    if supports(Left) && supports(Right) {
        Some((Left, Some(Right)))
    } else {
        [Default, Handles, Left, Right, All]
            .into_iter()
            .find(|&locality| supports(locality))
            .map(|locality| (locality, None))
    }
}

struct Motor {
    locality: Locality,
    playback: Option<Playback<Engine>>,
}

impl Motor {
    fn new(locality: Locality) -> Self {
        Self {
            locality,
            playback: None,
        }
    }

    fn update(
        &mut self,
        device: &GCDeviceHaptics,
        pulse: Option<MotorPulse>,
        now: Instant,
    ) -> Result<(), String> {
        let request = match pulse {
            Some(pulse) if pulse.intensity > 0.0 => Request::Play(pulse),
            Some(_) => Request::Stop,
            None => Request::Maintain,
        };
        if self.playback.is_none() && matches!(request, Request::Play(_)) {
            let engine = with_core_haptics(|| Engine::new(device, self.locality))?;
            self.playback = Some(Playback::new(engine));
        }
        self.playback
            .as_mut()
            .map_or(Ok(()), |playback| playback.advance(request, now))
    }

    fn stop(&mut self, now: Instant) -> RuntimeCloseProgress {
        let Some(playback) = &mut self.playback else {
            return RuntimeCloseProgress::Complete;
        };
        let _ = playback.advance(Request::Stop, now);
        playback.stop_progress()
    }
}

impl Drop for Motor {
    fn drop(&mut self) {
        if let Some(mut playback) = self.playback.take() {
            // Physical disconnect stops the engine independently of this best-effort stop.
            // The runtime keeps the engine owned through a normal close.
            let _ = playback.advance(Request::Stop, Instant::now());
            let _ = with_core_haptics(move || {
                drop(playback);
                Ok(())
            });
        }
    }
}

type Player = Retained<ProtocolObject<dyn CHHapticPatternPlayer>>;

struct Engine {
    invalidated: Arc<AtomicBool>,
    player: Option<Player>,
    native: Retained<CHHapticEngine>,
}

impl Engine {
    fn new(device: &GCDeviceHaptics, locality: Locality) -> Result<Self, String> {
        // SAFETY: This is the public macOS 11 GameController method. objc2-game-controller
        // 0.3.2 omits its macOS declaration. Discovery checks the selector and locality.
        let native: Option<Retained<CHHapticEngine>> =
            unsafe { msg_send![device, createEngineWithLocality: locality.native()] };
        let native = native.ok_or_else(|| format!("no CoreHaptics engine for {locality:?}"))?;
        let invalidated = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&invalidated);
        let reset = Arc::clone(&invalidated);
        let on_stop = RcBlock::new(move |_: CHHapticEngineStoppedReason| invalidate(&stopped));
        let on_reset = RcBlock::new(move || invalidate(&reset));

        // SAFETY: The engine copies both blocks. They hold only atomic state and can execute
        // or be destroyed on CoreHaptics' callback queue.
        unsafe {
            native.setPlaysHapticsOnly(true);
            // Automatic shutdown allows the next player to start the engine implicitly.
            native.setAutoShutdownEnabled(false);
            native.setStoppedHandler(RcBlock::as_ptr(&on_stop));
            native.setResetHandler(RcBlock::as_ptr(&on_reset));
        }
        Ok(Self {
            invalidated,
            player: None,
            native,
        })
    }
}

impl HapticOutput for Engine {
    fn start(&mut self, completion: &Completion) -> Result<(), String> {
        with_core_haptics(|| {
            self.player = None;
            self.invalidated.store(false, Ordering::Release);
            let handler = completion_handler(completion);
            // SAFETY: The engine copies the block, which carries only atomic state.
            unsafe {
                self.native
                    .startWithCompletionHandler(RcBlock::as_ptr(&handler))
            };
            Ok(())
        })
    }

    fn take_invalidation(&mut self) -> bool {
        self.invalidated.swap(false, Ordering::AcqRel)
    }

    fn release_player(&mut self) {
        let _ = with_core_haptics(|| {
            drop(self.player.take());
            Ok(())
        });
    }

    fn play(&mut self, pulse: MotorPulse) -> Result<(), String> {
        // SAFETY: Request routing has clamped intensity and duration. The pattern is a finite
        // continuous haptic event, and all players belong to this engine.
        with_core_haptics(|| unsafe {
            if let Some(player) = &self.player {
                // Preserve the bool even if CoreHaptics returns failure without an NSError.
                let mut error = None::<Retained<NSError>>;
                let canceled: Bool = msg_send![&**player, cancelAndReturnError: Some(&mut error)];
                if !canceled.as_bool() {
                    return Err(error.map_or_else(
                        || "CoreHaptics could not cancel the previous player".into(),
                        |error| error.to_string(),
                    ));
                }
                self.player = None;
            }
            let parameter = CHHapticEventParameter::initWithParameterID_value(
                CHHapticEventParameter::alloc(),
                CHHapticEventParameterIDHapticIntensity,
                pulse.intensity,
            );
            let parameters = NSArray::from_retained_slice(&[parameter]);
            let event = CHHapticEvent::initWithEventType_parameters_relativeTime_duration(
                CHHapticEvent::alloc(),
                CHHapticEventTypeHapticContinuous,
                &parameters,
                0.0,
                pulse.duration.as_secs_f64(),
            );
            let events = NSArray::from_retained_slice(&[event]);
            let pattern = CHHapticPattern::initWithEvents_parameters_error(
                CHHapticPattern::alloc(),
                &events,
                &NSArray::from_slice(&[]),
            )
            .map_err(|error| error.to_string())?;
            let player = self
                .native
                .createPlayerWithPattern_error(&pattern)
                .map_err(|error| error.to_string())?;
            player
                .startAtTime_error(CHHapticTimeImmediate)
                .map_err(|error| error.to_string())?;
            self.player = Some(player);
            Ok(())
        })
    }

    fn stop(&mut self, completion: &Completion) -> Result<(), String> {
        with_core_haptics(|| {
            let handler = completion_handler(completion);
            // SAFETY: The engine copies the block, which carries only atomic state.
            // An explicit engine stop also stops playback if player cancellation failed.
            unsafe {
                self.native
                    .stopWithCompletionHandler(RcBlock::as_ptr(&handler))
            };
            Ok(())
        })
    }
}

fn with_core_haptics<T>(call: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(|| autoreleasepool(|_| call())))
        .unwrap_or_else(|_| Err("CoreHaptics panicked".into()))
}

fn invalidate(restart: &AtomicBool) {
    let _ = catch_unwind(|| restart.store(true, Ordering::Release));
}

fn completion_handler(completion: &Completion) -> RcBlock<dyn Fn(*mut NSError)> {
    let completion = completion.clone();
    RcBlock::new(move |error: *mut NSError| {
        let _ = catch_unwind(|| completion.finish(error.is_null()));
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_split_handles_or_one_shared_locality() {
        use Locality::{Default, Handles, Left, Right};

        assert_eq!(
            select_localities(|locality| [Default, Left, Right].contains(&locality)),
            Some((Left, Some(Right)))
        );
        assert_eq!(
            select_localities(|locality| [Default, Left].contains(&locality)),
            Some((Default, None))
        );
        assert_eq!(
            select_localities(|locality| locality == Handles),
            Some((Handles, None))
        );
        assert_eq!(select_localities(|_| false), None);
    }
}
