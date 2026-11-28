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

With `nara/gamepad`, desktop `DefaultPlugins` installs reusable Windows Gaming Input on Windows.
To specify native setup yourself, use `.without_gamepad()` and add `GilrsInputPlugin` after
`InputPlugin`. Standalone games on Linux, macOS, or Windows can select `process_owned(true)` to
enable the pinned Gilrs force-feedback worker. The process-owned backend relies on process exit
for final worker shutdown. Linux builds require `libudev-dev` and `pkg-config`.

The default route is the first window and primary seat. Use `GilrsDevices` to check availability
and assign controllers, `GamepadButton::code()` and `GamepadAxis::code()` for bindings, and
`Messages<GamepadRumble>` to request pulses or stops. Failed native initialization keeps keyboard,
mouse, and synthetic input available. Polling runs once before projection in ordinary frames and
in exact fixed steps. Games that wait for explicit frame requests need to continue driving frames
while controller input is enabled. See the
[third-party notice](THIRD-PARTY-NOTICES.md) for controller mapping credits.
