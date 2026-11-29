# Input

Install `InputPlugin` to project keyboard, mouse, touch, and controller input. The Winit runner
writes `InputEdge` messages automatically. A headless host can write the same messages with
`World::write_message` before updating or stepping the app.

Install `ActionMaps::new(ActionMap::from_bindings(bindings)?)` as a resource for a single-seat game.
Read `ActionState::button`, `axis`, or `axis_2d` in `FixedUpdate`. The two-dimensional accessor
reads `<action>.x` and `<action>.y`. Use `axis_2d_with_deadzone` for a circular dead zone and response
curve. On a frame with several fixed ticks, held values are the same in every tick. Read ordered
actions or `just_pressed` and `just_released` once per frame after `InputSet::ResolveActions` in
`PreUpdate`, or in `FrameIntentSet::Collect` to include exact steps. Use `ActionState::for_seat` for
other seats, `ActiveInputDevice` for control prompts, and `ActionBuffer` for single-use press timing.

UI adapters inspect `InputFrame::edges()` in `InputSet::RouteUi` and call `consume(index)` for an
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

To edit a binding, start a window-and-seat scoped `InputCapture` from the rebind control. Read its
result and pass the selected slot, the original `ActionBinding`, the captured input, and a
`RebindPolicy` to `ActionMap::rebind`. A successful change releases actions held by the previous
configuration during the next resolution. Read fresh slots after each edit.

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

The default route is the first window and primary seat. Use `GamepadDevices` to check availability
and assign controllers. Assignments take effect at the start of the next native poll. Use
`GamepadButton::code()` and `GamepadAxis::code()` for bindings and
`Messages<GamepadRumble>` to request pulses or stops on devices reporting `supports_rumble()`.
Failed native initialization keeps keyboard, mouse, and synthetic input available. Polling runs
once before projection in ordinary frames and exact fixed steps. Games that wait for explicit
frame requests need to continue driving frames while controller input is enabled. See the
[third-party notice](THIRD-PARTY-NOTICES.md) for controller mapping credits.
