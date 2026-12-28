//! Explicit logical test host. No native device, audio or window APIs are invoked.
use nara_dev_protocol::session_rpc::*;
use nara_ecs::{Resource, World};
use nara_window::{LifecycleEvent as Event, *};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeSet, num::NonZeroU64};

#[derive(Resource)]
#[component(on_insert = attach)]
pub struct LifecycleTestHost {
    input: LifecycleInputPort,
    windows: BTreeSet<u64>,
    pub(super) elapsed_ms: u64,
    pub pressure: MemoryPressureLevel,
}

// Resource hooks also run for hosts inserted after runtime startup. Defer structural
// changes until Bevy has registered the resource entity.
fn attach(
    mut world: nara_ecs::bevy_ecs::world::DeferredWorld<'_>,
    _: nara_ecs::lifecycle::HookContext,
) {
    world.commands().queue(|w: &mut World| {
        let Some(host) = w.get_resource::<LifecycleTestHost>() else {
            return;
        };
        let ids = host.windows.clone();
        let headless = !w.contains_resource::<LifecycleStateMachine>();
        let machine = w.get_resource_or_init::<LifecycleStateMachine>();
        if headless {
            let _ = machine.record(Event::ApplicationResumed);
            for event in [
                Event::DeviceAvailable {
                    epoch: NonZeroU64::MIN,
                },
                Event::AudioAvailable {
                    epoch: NonZeroU64::MIN,
                },
            ] {
                let _ = machine.record(event);
            }
            for id in ids {
                let window = WindowId::new(id);
                for event in [
                    Event::WindowCreated {
                        window,
                        generation: generation(),
                    },
                    Event::FocusChanged {
                        window,
                        focused: true,
                    },
                    Event::SurfaceBound {
                        stamp: WindowSurfaceStamp::offscreen(window, 1, 0),
                    },
                ] {
                    let _ = machine.record(event);
                }
            }
        }
        let port = machine.input_port();
        w.resource_mut::<LifecycleTestHost>().input = port;
    });
}
impl Default for LifecycleTestHost {
    fn default() -> Self {
        Self {
            input: Default::default(),
            windows: BTreeSet::from([1]),
            elapsed_ms: 0,
            pressure: Default::default(),
        }
    }
}
impl LifecycleTestHost {
    pub(crate) fn lifecycle(&self) -> &LifecycleInputPort {
        &self.input
    }
    /// Configure logical windows before inserting this host into a headless world.
    pub fn add_window(&mut self, id: u64) -> bool {
        id != 0 && self.windows.len() < 16 && self.windows.insert(id)
    }
    pub(super) fn has_window(&self, id: u64) -> bool {
        self.windows.contains(&id)
    }
    pub(super) fn emit(&mut self, event: Event) -> TransitionOutcome {
        self.input
            .send(event)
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
        w.get_resource::<LifecycleTestHost>()
            .ok_or("fault_injection_unavailable")?;
        let machine = w
            .get_resource::<LifecycleStateMachine>()
            .ok_or("fault_injection_unavailable")?;
        let args = Value::Object(a.args.clone());
        let mut elapsed = 0;
        let event = match a.action_id.as_str() {
            "test.surface_lost" => {
                let Surface { window } = serde_json::from_value(args).map_err(|_| INVALID)?;
                let window = WindowId::new(window);
                let s = machine.window(window).ok_or(INVALID)?;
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
                epoch: machine.snapshot(None).gpu_epoch.ok_or(INVALID)?,
            },
            "test.application_suspend" => Event::ApplicationSuspended,
            "test.audio_interrupted" => Event::AudioInterrupted {
                epoch: machine.snapshot(None).audio_epoch.ok_or(INVALID)?,
            },
            "test.audio_resume" => Event::AudioResumed {
                epoch: machine.snapshot(None).audio_epoch.ok_or(INVALID)?,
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
            Event::ApplicationSuspended => *suspended = true,
            Event::ApplicationResumed if !*suspended => return Err("invalid_resume"),
            Event::ApplicationResumed => *suspended = false,
            _ => (),
        }
        self.commit_input(state);
        Ok(())
    }
    pub(crate) fn commit_input(self, state: &mut super::input::State) {
        match self.event {
            Event::ApplicationSuspended | Event::DeviceLost { .. } => state.revoke(),
            Event::SurfaceLost { stamp } => state.blur(stamp.window.get()),
            _ => (),
        }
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
        h.elapsed_ms = h.elapsed_ms.saturating_add(self.elapsed);
        let elapsed = h.elapsed_ms;
        let mut machine = w.resource_mut::<LifecycleStateMachine>();
        machine.set_frame_position(frame, tick);
        let outcome = machine
            .record_at(self.event, elapsed)
            .unwrap_or(TransitionOutcome::Rejected);
        let seq = machine.sequence();
        if outcome == TransitionOutcome::Applied
            && let Event::MemoryPressure { level } = self.event
        {
            w.resource_mut::<LifecycleTestHost>().pressure = level;
        }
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
