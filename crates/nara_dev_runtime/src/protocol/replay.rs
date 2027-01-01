//! Resolved input cannot be losslessly mapped back to physical key events. A reserved
//! StepFixed action supplies one override per tick, acknowledged only after publication.
use super::*;
use nara_app::FixedTime;
use nara_input::{
    ActionBuffer, ActionEdge, ActionPhase, ActionValue, AxisValue, FixedActionState,
    FixedInputOverride, InputBinding, InputSeatId, KeyCode, MouseAxis, MouseButton,
    RecordedActions,
};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) const ACTION: &str = "nara.replay.fixed.v1";

// The runtime must also build without nara_input's optional replay and serde features.
#[derive(Deserialize)]
enum ValueWire {
    Button(bool),
    Axis(f32),
    Axis2d([f32; 2]),
}
impl ValueWire {
    fn resolve(self) -> Result<ActionValue, String> {
        Ok(match self {
            Self::Button(b) => ActionValue::Button(b),
            Self::Axis(x) => ActionValue::Axis(AxisValue::new(x).map_err(|e| e.to_string())?),
            Self::Axis2d(v) => ActionValue::axis2d(nara_core::Vec2::from_array(v)),
        })
    }
}
#[derive(Deserialize)]
enum Binding {
    Key(String),
    Mouse(u16),
    GamepadButton(u16),
    GamepadAxis(u16),
    Motion(bool),
    Wheel(bool),
    Other(u16),
}
impl Binding {
    fn resolve(self) -> Result<InputBinding, String> {
        let axis = |y| if y { MouseAxis::Y } else { MouseAxis::X };
        Ok(match self {
            Self::Key(k) => InputBinding::Key(KeyCode::from_wire_name(&k).ok_or("unknown key")?),
            Self::Mouse(0) => InputBinding::Mouse(MouseButton::Left),
            Self::Mouse(1) => InputBinding::Mouse(MouseButton::Right),
            Self::Mouse(2) => InputBinding::Mouse(MouseButton::Middle),
            Self::Mouse(_) => return Err("unknown mouse button".into()),
            Self::Other(n) => InputBinding::Mouse(MouseButton::Other(n)),
            Self::GamepadButton(b) => InputBinding::GamepadButton(b),
            Self::GamepadAxis(a) => InputBinding::GamepadAxis(a),
            Self::Motion(y) => InputBinding::MouseMotionAxis(axis(y)),
            Self::Wheel(y) => InputBinding::MouseWheelAxis(axis(y)),
        })
    }
}
#[derive(Deserialize)]
struct Edge(u32, String, String, u8, ValueWire, Option<Binding>);
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    tick: u64,
    delta: Option<Duration>,
    held: Vec<(u32, String, String, ValueWire)>,
    continuous: Vec<(u32, String, String, ValueWire)>,
    host_frame: bool,
    clear_buffer: bool,
    edges: Vec<Edge>,
    progress: Vec<(u32, String, String, f32)>,
    discard: Vec<u32>,
    continuation: bool,
    strict: bool,
    expected: Option<Expected>,
}
fn key(
    seat: u32,
    id: String,
    ctx: String,
) -> Result<(InputSeatId, nara_input::ActionId, nara_input::ActionContext), String> {
    Ok((
        InputSeatId::new(seat),
        nara_input::ActionId::new(id).map_err(|e| e.to_string())?,
        nara_input::ActionContext::new(ctx).map_err(|e| e.to_string())?,
    ))
}
#[derive(Deserialize)]
struct Expected {
    digest: [u8; 32],
    events: Option<Vec<Value>>,
    delta: Duration,
}
pub(super) struct StepInput {
    tick: u64,
    delta: Option<Duration>,
    input: RecordedActions,
    pub(super) host_frame: bool,
    clear_buffer: bool,
    strict: bool,
    expected: Option<Expected>,
}
impl StepInput {
    pub(super) fn decode(call: TickActionCall, tick: u64) -> Result<Self, String> {
        let step: Step =
            serde_json::from_value(Value::Object(call.args)).map_err(|e| e.to_string())?;
        // Only the transport action is reserved. InputAction identifiers in held,
        // continuous, progress and edges deliberately do not use this namespace.
        if classify_dev_action(&call.action_id) == DevelopmentActionClass::LifecycleFault
            || call.action_id != ACTION
            || step.tick != tick
            || step.delta.is_none() != step.continuation
            || step.clear_buffer && !step.continuation
        {
            return Err("invalid replay sequence".into());
        }
        let mut held = Vec::new();
        for (s, i, c, v) in step.held {
            let (s, i, c) = key(s, i, c)?;
            held.push((s, i, c, v.resolve()?))
        }
        let mut continuous = Vec::new();
        for (s, i, c, v) in step.continuous {
            let (s, i, c) = key(s, i, c)?;
            continuous.push((s, i, c, v.resolve()?));
        }
        let mut progress = Vec::new();
        for (s, i, c, v) in step.progress {
            let (s, i, c) = key(s, i, c)?;
            progress.push((s, i, c, v))
        }
        let mut edges = Vec::new();
        for Edge(s, i, c, p, v, b) in step.edges {
            let (seat, action, context) = key(s, i, c)?;
            let phase = match p {
                0 => ActionPhase::Started,
                1 => ActionPhase::Changed,
                2 => ActionPhase::Released,
                _ => return Err("unknown phase".into()),
            };
            edges.push(ActionEdge {
                seat,
                action,
                context,
                phase,
                value: v.resolve()?,
                binding: b.map(Binding::resolve).transpose()?,
            });
        }
        let input = RecordedActions::from_parts(held, edges, progress)
            .and_then(|input| input.with_continuous(continuous))
            .and_then(|input| {
                input.with_buffer_discards(step.discard.into_iter().map(InputSeatId::new))
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            tick,
            delta: step.delta,
            input,
            host_frame: step.host_frame,
            clear_buffer: step.clear_buffer,
            strict: step.strict,
            expected: step.expected,
        })
    }
    pub(super) fn validate(&self, w: &World) -> Result<FixedInputOverride, String> {
        if self.host_frame && self.delta.is_none()
            || self
                .delta
                .is_some_and(|d| d != w.resource::<FixedTime>().timestep())
        {
            return Err(format!("fixed delta mismatch at tick {}", self.tick));
        }
        if w.contains_resource::<FixedInputOverride>() || !w.contains_resource::<FixedActionState>()
        {
            return Err("requires InputPlugin and exclusive fixed input".into());
        }
        if w.get_resource::<DevRuntimeProviders>()
            .and_then(|p| p.replay_observer)
            .is_none()
        {
            return Err("register a gameplay replay observer".into());
        }
        FixedInputOverride::new(self.tick, self.input.clone()).map_err(|e| e.to_string())
    }
    pub(super) fn install(&self, w: &mut World) -> Result<(), String> {
        let input = self.validate(w)?;
        if self.clear_buffer
            && let Some(mut buffer) = w.get_resource_mut::<ActionBuffer>()
        {
            buffer.clear();
        }
        w.insert_resource(input);
        w.insert_resource(ReplayOverride);
        Ok(())
    }
    pub(super) fn complete(
        &self,
        w: &mut World,
        index: usize,
    ) -> Result<(ActionReceipt, bool), String> {
        ReplayOverride::clear(w);
        let time = w.resource::<FixedTime>();
        let published = w
            .get_resource::<FixedActionState>()
            .ok_or("fixed input missing after step")?
            .snapshot();
        // ActionState enumerates by context then action, while from_parts sorts by action then context.
        let canonical = RecordedActions::from_parts(
            published.held().iter().cloned(),
            published.edges().iter().cloned(),
            published.progress().iter().cloned(),
        )
        .and_then(|input| input.with_continuous(published.continuous().iter().cloned()))
        .and_then(|input| input.with_buffer_discards(published.buffer_discards().iter().copied()))
        .map_err(|e| e.to_string())?;
        if time.tick() != self.tick || canonical != self.input {
            return Err(format!(
                "tick {} did not publish requested input",
                self.tick
            ));
        }
        let observer = w
            .get_resource::<DevRuntimeProviders>()
            .and_then(|p| p.replay_observer)
            .ok_or("missing observer")?;
        let (digest, events) = observe_safely(|| observer(w))?;
        let mut value = json!({"digest":digest,"events":events,"delta":time.delta()});
        let events_match = self
            .expected
            .as_ref()
            .and_then(|e| e.events.as_ref())
            .is_none_or(|expected| value["events"].as_array() == Some(expected));
        let stop = self.strict
            && self
                .expected
                .as_ref()
                .is_some_and(|e| e.digest != digest || e.delta != time.delta() || !events_match);
        // A whole host frame is indivisible. For large samples return the exact
        // ordered comparison instead of sending the event list back over the wire.
        if self.host_frame
            || serde_json::to_vec(&value).map_err(|e| e.to_string())?.len() > 120 * 1024
        {
            value["events"] = json!([]);
            value["events_match"] = json!(events_match);
        }
        Ok((
            ActionReceipt {
                index,
                tick: self.tick,
                action_id: ACTION.into(),
                ok: true,
                value: Some(value),
                error: None,
            },
            stop,
        ))
    }
}

use nara_app::RuntimeTimeSettings;
#[derive(nara_ecs::Resource)]
pub(super) struct HostFrame {
    steps: Vec<StepInput>,
    pub receipts: Vec<ActionReceipt>,
    pub failure: Option<String>,
    settings: RuntimeTimeSettings,
    max_steps: u32,
}
impl DevRuntimeProviders {
    pub(crate) fn register_frame_observer(
        app: &mut nara_app::App,
    ) -> Result<(), nara_app::PluginError> {
        let installed = {
            let world = app.world_mut()?;
            let mut providers = world.resource_mut::<Self>();
            std::mem::replace(&mut providers.frame_observer_installed, true)
        };
        if !installed {
            app.register_close_participant(
                nara_app::RuntimeCloseParticipantId::new("nara.dev-runtime.replay"),
                ReplayClose,
            )?;
            // The host already budgeted this frame's ticks. A failed commit leaves
            // no recorded input for the next tick, so veto it before simulation.
            app.add_fixed_tick_gate(|w| {
                w.get_resource::<HostFrame>()
                    .is_none_or(|frame| frame.failure.is_none())
            });
            app.on_fixed_commit(HostFrame::commit);
        }
        Ok(())
    }
}
impl HostFrame {
    pub fn begin(w: &mut World, steps: Vec<StepInput>) -> Result<(), String> {
        let time = *w.resource::<FixedTime>();
        let settings = *w.resource::<RuntimeTimeSettings>();
        let count = steps.len() as u32;
        if steps.iter().any(|s| s.delta != Some(time.timestep())) || !time.debt().is_zero() {
            return Err("incompatible recorded frame clock".into());
        }
        // The runner supplies wall time. Clamp it to one nanosecond per recorded
        // step and scale that interval to the fixed timestep for one elapsed frame.
        let nanos = time.timestep().as_nanos();
        let mut scale = nanos as f32;
        if (scale as u128) < nanos {
            scale = scale.next_up();
        }
        let clock = RuntimeTimeSettings::new(true, scale, Duration::from_nanos(count.into()))
            .map_err(|e| e.to_string())?;
        let mut fixed = time;
        fixed
            .set_max_steps_per_frame(count.max(time.max_steps_per_frame()))
            .map_err(|e| e.to_string())?;
        steps[0].install(w)?;
        w.insert_resource(fixed);
        w.insert_resource(clock);
        w.insert_resource(Self {
            steps,
            receipts: vec![],
            failure: None,
            settings,
            max_steps: time.max_steps_per_frame(),
        });
        Ok(())
    }
    fn commit(w: &mut World) {
        if !w.contains_resource::<Self>() {
            return;
        }
        w.resource_scope(|w, mut frame: nara_ecs::Mut<Self>| {
            let i = frame.receipts.len();
            if frame.failure.is_some() {
                return;
            }
            let result = (|| {
                let step = frame.steps.get(i).ok_or("unexpected extra tick")?;
                let (receipt, _) = step.complete(w, i)?;
                frame.receipts.push(receipt);
                if let Some(next) = frame.steps.get(i + 1) {
                    next.install(w)?;
                }
                Ok::<_, String>(())
            })();
            frame.failure = result.err();
            if frame.failure.is_some() || frame.receipts.len() == frame.steps.len() {
                w.insert_resource(frame.settings);
            }
        });
    }
    pub fn finish(w: &mut World) -> Result<Self, String> {
        if !w.contains_resource::<FixedTime>() {
            return Err("missing fixed clock".into());
        }
        let frame = w.remove_resource::<Self>().ok_or("missing host frame")?;
        ReplayOverride::clear(w);
        w.insert_resource(frame.settings);
        if let Err(e) = w
            .resource_mut::<FixedTime>()
            .set_max_steps_per_frame(frame.max_steps)
        {
            w.insert_resource(frame);
            return Err(e.to_string());
        }
        Ok(frame)
    }
}

#[derive(nara_ecs::Resource)]
pub(super) struct ReplayOverride;

impl ReplayOverride {
    pub(super) fn clear(world: &mut World) {
        if world.remove_resource::<Self>().is_some() {
            world.remove_resource::<FixedInputOverride>();
        }
    }
}

// Native runners can retire the runtime directly after AppExit, without another host poll.
struct ReplayClose;

impl nara_app::RuntimeCloseParticipant for ReplayClose {
    fn begin_close(
        &mut self,
        context: &mut nara_app::RuntimeCloseContext<'_>,
    ) -> Result<nara_app::RuntimeCloseProgress, nara_app::RuntimeCloseParticipantError> {
        self.poll_close(context)
    }

    fn poll_close(
        &mut self,
        context: &mut nara_app::RuntimeCloseContext<'_>,
    ) -> Result<nara_app::RuntimeCloseProgress, nara_app::RuntimeCloseParticipantError> {
        context.with_world_mut(|world| {
            if world.contains_resource::<HostFrame>() {
                HostFrame::finish(world).map_err(|_| {
                    nara_app::RuntimeCloseParticipantError::retryable("replay_cleanup")
                })?;
            }
            ReplayOverride::clear(world);
            Ok(nara_app::RuntimeCloseProgress::Complete)
        })
    }
}
