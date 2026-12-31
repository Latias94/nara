# Input

Install `InputPlugin` to project keyboard, mouse, touch, and controller input. The Winit runner
writes `InputEdge` messages automatically. A headless host can write the same messages with
`World::write_message` before updating or stepping the app.

Install `ActionMaps::new(ActionMap::from_bindings(bindings)?)` as a resource for a single-seat game.
Read `FixedActionState::button`, `axis`, or `axis_2d` in `FixedUpdate`. Declare native vectors with
`ActionMapBuilder::wasd`, `arrow_keys`, or `bind_axis_2d` with an `Axis2dBinding` for a stick,
mouse motion, or custom directions. Use `bind_key` for buttons and `build` to create the live map
from the declared contexts and bindings. Vector values use radial clamping. `axis_2d` also reads
`<action>.x` and `<action>.y` when there is no native value. Apply a radial response to those scalar
pairs with `axis_2d_with_deadzone`.
When several fixed ticks run in one frame, each sees held values. Only the first consumes
accumulated edges, relative motion, and tap pulses. For display-frame input, read `ActionState`
after `InputSet::ResolveActions` in `PreUpdate`, or in `FrameIntentSet::Collect` to include exact
steps. Use `ActionState::for_seat` for other seats and `pressed_in`, `axis_in`, or
`axis_2d_in` to select a context.

Use `ActionBinding::mouse_motion_axis` and `mouse_wheel_axis` for frame-local normalized scalars.
Motion uses relative device input when available and cursor movement otherwise. Wheel bindings sum
unconsumed scroll samples as reported by the window host before normalization. The `MouseWheel`
message exposes their original line or pixel units.

Binding triggers default to `Down`. `with_hold` starts once at its threshold and reports normalized
`trigger_progress` until release. `with_tap` and `with_double_tap` emit pulses on qualified releases.
The double-tap gap is measured from the first release to the second press. Timed triggers use real
frame time, including the supplied delta in exact steps. `with_chord` requires its modifiers in the
same window and seat. Use `ActionBuffer::record_for_seat` and `consume_for_seat` to keep a press for
one use. `InputPlugin` ages buffered presses once per fixed simulation tick using `FixedTime::delta()`,
before recording that tick's gameplay `Started` edges. A display frame with no fixed step does not
age the buffer.

UI adapters inspect `InputFrame::edges()` in `InputSet::RouteUi` and call `consume_by(index, owner)` for an
edge the UI handles. Register the routing system in `First` and `FrameIntent` to cover frame updates
and exact fixed steps. Skip routing when `InputFrame::is_resolved()` is true. The raw `ButtonInput`
resources still show physical input after consumption. A release always clears an existing gameplay
hold. `TextInput`, `ImeEvent`, `MouseWheel`, `TouchInput`, and `GamepadInput` are Bevy messages.

With `serde`, deserializing an action definition uses the same builder as code-defined bindings.
This RON definition binds Space to `jump`.

```ron
(
    contexts: [(context: "gameplay", enabled: true)],
    bindings: [(action: "jump", input: Key(Space), context: "gameplay")],
)
```

## Navigation, settings and diagnostics

`InputPlugin` supplies `ui.navigation` even for seats without a gameplay map. Read
`InputFrame::navigation_sample` in projected edge order. A screen that accepts the event calls
`consume_by(index, InputConsumptionOwner::Ui)`. The stick preview has its own axis history.
Push `InputContextLayer::new(ActionContext::navigation(), 300, ModalPolicy::BlockLower)` for a
modal and keep its token for removal. The next live fixed capture discards pre-modal gameplay
presses even when both transitions happen between ticks.

To customize navigation, include `ActionMapBuilder::default_navigation` in the seat definition.
Use `ActionMaps::set_confirm_convention` to swap the UI face buttons. `PromptResolver` reads
these effective bindings and accepts headless layout descriptions through `with_devices`.
Use `InputSettingsModel::begin_rebind_by_id` for named slots, then `RebindSession::listen` and
`InputSettingsModel::feed_input`. The session freezes its cancellation controls. Apply edits
with `apply_live` before reading actions in the same system. After direct map replacement call
`ActionState::invalidate_mappings` before those reads. Live fixed capture also checks revisions.
Use `recover_overrides` for typed settings or `recover_entries` for independently decoded records.

`InputTrace` starts disabled. Call `enable(InputTrace::DEFAULT_CAPACITY)` to retain a rolling
history. To correlate a synthetic batch, allocate one ID from `InputCorrelationLedger` and attach
it to every source edge with `InputEdge::with_correlation`. After routing, use each record's
`edge_id` with `InputCausalState::why`. The receipt producer owns finalization. Text and IME
payloads never enter trace records.

## Native gamepads

With `nara/gamepad`, desktop `DefaultPlugins` installs Windows Gaming Input on Windows and
GameController on macOS. To choose the initial route or device limits, use `.without_gamepad()`
and add `GamepadPlugin` after `InputPlugin`. Run the macOS provider on the application's main
thread. It uses the default main handler queue and unclaimed extended-gamepad handlers. A host
that manages GameController itself can leave the provider disabled with `.without_gamepad()`.
Closing the runtime removes the handlers it owns. When the event queue fills, the provider
coalesces axis samples first and reconciles the control state if digital edges exceed capacity.

Standalone games on Linux select `GamepadPlugin::process_owned(false)` to enable evdev. Use
`GamepadPlugin::process_owned(true)` to enable rumble on capable devices through Gilrs on Windows
and Linux or through CoreHaptics on macOS. The pinned Gilrs worker relies on process exit for its
final shutdown. Linux builds require `libudev-dev` and `pkg-config`.

The default route is the first window and primary seat. Use `GamepadDevices` to check availability,
read the connected controller's `layout()`, and assign controllers. Assignments take effect at the
start of the next native poll. Use `ActionBinding::gamepad_button` and `gamepad_axis`
with `GamepadButton` and `GamepadAxis` for standard controls. The `_raw` constructors accept numeric
codes. `Messages<GamepadRumble>` accepts device-routed commands and pulses from
`GamepadRumble::request_for_seat` for connected controllers that support rumble.
Failed native initialization keeps keyboard, mouse, and synthetic input available. Polling runs
once before projection in ordinary frames and exact fixed steps. Games that wait for explicit
frame requests need to continue driving frames while controller input is enabled. See the
[third-party notice](THIRD-PARTY-NOTICES.md) for controller mapping credits.
