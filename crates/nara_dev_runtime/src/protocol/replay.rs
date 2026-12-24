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
    edges: Vec<Edge>,
    progress: Vec<(u32, String, String, f32)>,
    discard: Vec<u32>,
    continuation: bool,
    expected: Option<Value>,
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
pub(super) struct StepInput {
    tick: u64,
    delta: Option<Duration>,
    input: RecordedActions,
    discard: Vec<u32>,
    continuation: bool,
    expected: Option<Value>,
}
impl StepInput {
    pub(super) fn decode(call: TickActionCall, tick: u64) -> Result<Self, String> {
        let step: Step =
            serde_json::from_value(Value::Object(call.args)).map_err(|e| e.to_string())?;
        if call.action_id != ACTION
            || step.tick != tick
            || step.delta.is_none() != step.continuation
        {
            return Err("invalid replay sequence".into());
        }
        let mut held = Vec::new();
        for (s, i, c, v) in step.held {
            let (s, i, c) = key(s, i, c)?;
            held.push((s, i, c, v.resolve()?))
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
        let input =
            RecordedActions::from_parts(held, edges, progress).map_err(|e| e.to_string())?;
        Ok(Self {
            tick,
            delta: step.delta,
            input,
            discard: step.discard,
            continuation: step.continuation,
            expected: step.expected,
        })
    }
    pub(super) fn install(&self, w: &mut World) -> Result<(), String> {
        if self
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
        let input =
            FixedInputOverride::new(self.tick, self.input.clone()).map_err(|e| e.to_string())?;
        if let Some(mut buffer) = w.get_resource_mut::<ActionBuffer>() {
            if self.continuation {
                buffer.clear()
            } else if !self.discard.is_empty() {
                let snapshot = buffer.snapshot();
                for (seat, id, _) in snapshot.presses() {
                    if self.discard.contains(&seat.get()) {
                        buffer.consume_for_seat(seat, id);
                    }
                }
            }
        }
        w.insert_resource(input);
        Ok(())
    }
    pub(super) fn complete(
        &self,
        w: &mut World,
        index: usize,
    ) -> Result<(ActionReceipt, bool), String> {
        w.remove_resource::<FixedInputOverride>();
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
        let (digest, events) = observer(w)?;
        let value = json!({"digest":digest,"events":events,"delta":time.delta()});
        let stop = self
            .expected
            .as_ref()
            .is_some_and(|expected| expected != &value);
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
