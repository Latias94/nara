use nara_dev_protocol::session_rpc::TickActionCall;
use nara_input::{
    ActionPhase, ActionValue, InputBinding, MouseAxis, MouseButton, replay::RecordedTick,
};
use serde_json::{Value, json};

pub(super) const ACTION: &str = "nara.replay.fixed.v1";

pub(super) type Event = (String, Option<u64>, Option<u64>, Vec<i64>);
pub(super) fn events(entry: &RecordedTick) -> Option<Vec<Event>> {
    entry.sample.as_ref()?;
    Some(
        entry
            .sample
            .iter()
            .flat_map(|s| &s.events)
            .map(|e| (e.kind.clone(), e.actor, e.target, e.payload.clone()))
            .collect(),
    )
}

fn value(v: ActionValue) -> Value {
    match v {
        ActionValue::Button(b) => json!({"Button":b}),
        ActionValue::Axis(a) => json!({"Axis":a.get()}),
        ActionValue::Axis2d(a) => json!({"Axis2d":a.to_array()}),
    }
}
fn binding(b: InputBinding) -> Value {
    match b {
        InputBinding::Key(k) => json!({"Key":k.wire_name()}),
        InputBinding::Mouse(MouseButton::Other(n)) => json!({"Other":n}),
        InputBinding::Mouse(MouseButton::Left) => json!({"Mouse":0}),
        InputBinding::Mouse(MouseButton::Right) => json!({"Mouse":1}),
        InputBinding::Mouse(MouseButton::Middle) => json!({"Mouse":2}),
        InputBinding::GamepadButton(n) => json!({"GamepadButton":n}),
        InputBinding::GamepadAxis(n) => json!({"GamepadAxis":n}),
        InputBinding::MouseMotionAxis(a) => json!({"Motion":a==MouseAxis::Y}),
        InputBinding::MouseWheelAxis(a) => json!({"Wheel":a==MouseAxis::Y}),
    }
}
pub(super) fn action(
    tick: u64,
    offset: u32,
    entry: Option<&RecordedTick>,
    clear_buffer: bool,
    host_frame: bool,
    strict: bool,
) -> TickActionCall {
    let neutral = Default::default();
    let actions = entry.map_or(&neutral, RecordedTick::recorded_actions);
    let discard = actions
        .buffer_discards()
        .iter()
        .map(|s| s.get())
        .collect::<Vec<_>>();
    let held = actions
        .held()
        .iter()
        .map(|(s, i, c, v)| (s.get(), i.as_str(), c.as_str(), value(*v)))
        .collect::<Vec<_>>();
    let continuous = actions
        .continuous()
        .iter()
        .map(|(s, i, c, v)| (s.get(), i.as_str(), c.as_str(), value(*v)))
        .collect::<Vec<_>>();
    let progress = actions
        .progress()
        .iter()
        .map(|(s, i, c, v)| (s.get(), i.as_str(), c.as_str(), v))
        .collect::<Vec<_>>();
    let edges = actions
        .edges()
        .iter()
        .map(|e| {
            let phase = match e.phase {
                ActionPhase::Started => 0,
                ActionPhase::Changed => 1,
                ActionPhase::Released => 2,
            };
            (
                e.seat.get(),
                e.action.as_str(),
                e.context.as_str(),
                phase,
                value(e.value),
                e.binding.map(binding),
            )
        })
        .collect::<Vec<_>>();
    let expected = entry.map(|e| json!({"digest":e.digest,"events":events(e),"delta":e.delta}));
    let mut args = serde_json::Map::new();
    args.insert("tick".into(), tick.into());
    args.insert("held".into(), json!(held));
    args.insert("continuous".into(), json!(continuous));
    args.insert("clear_buffer".into(), clear_buffer.into());
    args.insert("host_frame".into(), host_frame.into());
    args.insert("edges".into(), json!(edges));
    args.insert("progress".into(), json!(progress));
    args.insert("discard".into(), json!(discard));
    args.insert("continuation".into(), entry.is_none().into());
    args.insert("strict".into(), strict.into());
    args.insert("expected".into(), json!(expected));
    args.insert("delta".into(), json!(entry.map(|e| e.delta)));
    TickActionCall {
        tick_offset: offset,
        action_id: ACTION.into(),
        args,
    }
}
