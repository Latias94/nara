use super::events;
use nara_dev_protocol::session_rpc::TickActionCall;
use nara_input::{
    ActionPhase, ActionState, ActionValue, InputBinding, MouseAxis, MouseButton,
    replay::{RecordedActions, RecordedTick},
};
use serde_json::{Value, json};

pub(super) const ACTION: &str = "nara.replay.fixed.v1";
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
pub(super) fn resolved(entry: &RecordedTick) -> RecordedActions {
    let mut state = ActionState::default();
    entry.load_input(&mut state);
    RecordedActions::from_state(&state)
}
/// Compare through nara_input's public execution verifier so the in-memory path
/// cannot silently drop a command hidden by the ActionState projection.
pub(super) fn check_projection(
    log: &nara_input::replay::ReplayLog,
    target: u64,
) -> Result<(), super::ReplayDriveError> {
    use nara_input::replay::{
        HeadlessReplayStep, ReplayObservation, ReplayVerification, run_headless_replay,
    };
    let projected = run_headless_replay(log, log.metadata().clone(), |entry| {
        Ok::<_, std::convert::Infallible>(HeadlessReplayStep {
            tick: entry.tick,
            delta: entry.delta,
            actions: resolved(entry),
            observation: ReplayObservation {
                digest: entry.digest,
                sample: entry.sample.clone(),
            },
        })
    })
    .map_err(|e| super::ReplayDriveError::InvalidLog(e.to_string()))?;
    if let Some(diff) = log
        .compare_execution(&projected, &ReplayVerification::BitExact)
        .divergence
        && diff.tick.unwrap_or_default() <= target
    {
        return Err(super::invalid(
            diff.tick.unwrap_or_default(),
            "input projection is incomplete, load the JSON with Recording::decode to preserve per-seat buffer clears",
        ));
    }
    Ok(())
}
pub(super) fn action(
    tick: u64,
    offset: u32,
    entry: Option<&RecordedTick>,
    discard: &[u32],
    strict: bool,
) -> TickActionCall {
    let actions = entry.map(resolved).unwrap_or_default();
    let held = actions
        .held()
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
    let expected = entry
        .filter(|_| strict)
        .map(|e| json!({"digest":e.digest,"events":events(e),"delta":e.delta}));
    let mut args = serde_json::Map::new();
    args.insert("tick".into(), tick.into());
    args.insert("held".into(), json!(held));
    args.insert("edges".into(), json!(edges));
    args.insert("progress".into(), json!(progress));
    args.insert("discard".into(), json!(discard));
    args.insert("continuation".into(), entry.is_none().into());
    args.insert("expected".into(), json!(expected));
    args.insert("delta".into(), json!(entry.map(|e| e.delta)));
    TickActionCall {
        tick_offset: offset,
        action_id: ACTION.into(),
        args,
    }
}
