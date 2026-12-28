//! Explicit logical test host. No native device, audio or window APIs are invoked.
use nara_dev_protocol::session_rpc::*;
use nara_ecs::{Resource, World};
use nara_window::{LifecycleEvent as Event, *};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeSet, num::NonZeroU64};

#[derive(Resource)]
pub struct LifecycleTestHost {
    pub(super) machine: LifecycleStateMachine,
    windows: BTreeSet<u64>,
    sequence: u64,
    pub(super) elapsed_ms: u64,
    pub pressure: MemoryPressureLevel,
}
struct LogicalEffects<'a>(&'a mut MemoryPressureLevel);
impl LifecycleEffectSink for LogicalEffects<'_> {
    fn emit(&mut self, e: LifecycleEffect) -> Result<(), LifecycleError> {
        if let LifecycleEffect::TrimCaches(level) = e {
            *self.0 = level;
        }
        Ok(())
    }
}
impl Default for LifecycleTestHost {
    fn default() -> Self {
        let mut host = Self {
            machine: Default::default(),
            windows: Default::default(),
            sequence: 0,
            elapsed_ms: 0,
            pressure: Default::default(),
        };
        host.emit(Event::ApplicationResumed);
        host.emit(Event::DeviceAvailable {
            epoch: NonZeroU64::MIN,
        });
        host.emit(Event::AudioAvailable {
            epoch: NonZeroU64::MIN,
        });
        host.add_window(1);
        host
    }
}
impl LifecycleTestHost {
    pub fn lifecycle(&self) -> &LifecycleStateMachine {
        &self.machine
    }
    pub fn add_window(&mut self, id: u64) -> bool {
        if id == 0 || self.windows.len() >= 16 || !self.windows.insert(id) {
            return false;
        }
        let window = WindowId::new(id);
        self.emit(Event::WindowCreated {
            window,
            generation: generation(),
        });
        self.emit(Event::FocusChanged {
            window,
            focused: true,
        });
        self.emit(Event::SurfaceBound {
            stamp: WindowSurfaceStamp::offscreen(window, 1, 0),
        });
        true
    }
    pub(super) fn has_window(&self, id: u64) -> bool {
        self.windows.contains(&id)
    }
    pub(super) fn emit(&mut self, event: Event) -> TransitionOutcome {
        self.sequence += 1;
        self.machine
            .apply(
                LifecycleEnvelope {
                    sequence: self.sequence,
                    observed_ms: self.elapsed_ms,
                    window_generation: Some(generation()),
                    event,
                },
                &mut LogicalEffects(&mut self.pressure),
            )
            .unwrap_or(TransitionOutcome::Rejected)
    }
}
pub(super) fn generation() -> WindowGeneration {
    WindowGeneration::new(NonZeroU64::MIN)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Surface {
    window: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Resume {
    elapsed_ms: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pressure {
    level: String,
}
#[derive(Clone, Copy)]
pub(crate) struct Fault {
    event: Event,
    elapsed: u64,
}
const INVALID: &str = "invalid_fault_arguments";
impl Fault {
    pub(crate) fn parse(w: &World, a: &TickActionCall) -> Result<Option<Self>, &'static str> {
        if classify_dev_action(&a.action_id) == DevelopmentActionClass::Gameplay {
            return Ok(None);
        }
        let h = w
            .get_resource::<LifecycleTestHost>()
            .ok_or("fault_injection_unavailable")?;
        let args = Value::Object(a.args.clone());
        let mut elapsed = 0;
        let event = match a.action_id.as_str() {
            "test.surface_lost" => {
                let Surface { window } = serde_json::from_value(args).map_err(|_| INVALID)?;
                let window = WindowId::new(window);
                let s = h.machine.window(window).ok_or(INVALID)?;
                Event::SurfaceLost {
                    stamp: WindowSurfaceStamp::offscreen(
                        window,
                        s.surface_generation.ok_or(INVALID)?,
                        s.geometry_revision,
                    ),
                }
            }
            "test.application_resume" => {
                let Resume { elapsed_ms } = serde_json::from_value(args).map_err(|_| INVALID)?;
                if elapsed_ms > 604_800_000 {
                    return Err(INVALID);
                }
                elapsed = elapsed_ms;
                Event::ApplicationResumed
            }
            "test.memory_pressure" => {
                let Pressure { level } = serde_json::from_value(args).map_err(|_| INVALID)?;
                Event::MemoryPressure {
                    level: match level.as_str() {
                        "normal" => MemoryPressureLevel::Normal,
                        "warning" => MemoryPressureLevel::Warning,
                        "critical" => MemoryPressureLevel::Critical,
                        _ => return Err(INVALID),
                    },
                }
            }
            _ if !a.args.is_empty() => return Err(INVALID),
            "test.device_lost" => Event::DeviceLost {
                epoch: NonZeroU64::MIN,
            },
            "test.application_suspend" => Event::ApplicationSuspended,
            "test.audio_interrupted" => Event::AudioInterrupted {
                epoch: NonZeroU64::MIN,
            },
            "test.audio_resume" => Event::AudioResumed {
                epoch: NonZeroU64::MIN,
            },
            _ => return Err(INVALID),
        };
        Ok(Some(Self { event, elapsed }))
    }
    pub(crate) fn simulation(self) -> Option<Option<std::time::Duration>> {
        match self.event {
            Event::ApplicationSuspended => Some(None),
            Event::ApplicationResumed => Some(Some(std::time::Duration::from_millis(self.elapsed))),
            _ => None,
        }
    }
    pub(crate) fn preview(
        self,
        suspended: &mut bool,
        state: &mut super::input::State,
    ) -> Result<(), &'static str> {
        match self.event {
            Event::ApplicationSuspended => {
                *suspended = true;
                state.revoke();
            }
            Event::ApplicationResumed if !*suspended => return Err("invalid_resume"),
            Event::ApplicationResumed => *suspended = false,
            Event::DeviceLost { .. } => state.revoke(),
            Event::SurfaceLost { stamp } => state.blur(stamp.window.get()),
            _ => (),
        }
        Ok(())
    }
    pub(crate) fn apply(
        self,
        w: &mut World,
        index: usize,
        tick: u64,
        a: &TickActionCall,
    ) -> ActionReceipt {
        let frame = w
            .get_resource::<nara_app::RuntimeFrameStatus>()
            .map_or(0, |f| f.frame);
        let Some(mut h) = w.get_resource_mut::<LifecycleTestHost>() else {
            return ActionReceipt {
                index,
                tick,
                action_id: a.action_id.clone(),
                ok: false,
                value: None,
                error: Some("fault_injection_unavailable".into()),
            };
        };
        h.machine.set_frame_position(frame, tick);
        h.elapsed_ms = h.elapsed_ms.saturating_add(self.elapsed);
        let outcome = h.emit(self.event);
        let seq = h.sequence;
        if let Event::SurfaceLost { stamp } = self.event {
            w.write_message(nara_input::InputEdge::new(
                nara_input::InputWindowId::new(stamp.window.get()),
                nara_input::InputSeatId::PRIMARY,
                nara_input::InputEdgeKind::Window(nara_input::InputWindowEvent::SurfaceRetired),
            ));
        }
        if matches!(
            self.event,
            Event::ApplicationSuspended | Event::DeviceLost { .. }
        ) {
            w.write_message(nara_input::InputEdge::primary(
                nara_input::InputEdgeKind::Window(
                    nara_input::InputWindowEvent::ApplicationSuspended,
                ),
            ));
        }
        ActionReceipt {
            index,
            tick,
            action_id: a.action_id.clone(),
            ok: outcome != TransitionOutcome::Rejected,
            value: Some(
                json!({"transition_seq":seq,"outcome":outcome as u8,"elapsed_ms":self.elapsed}),
            ),
            error: None,
        }
    }
}
