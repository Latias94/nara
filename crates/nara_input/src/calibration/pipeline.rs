use std::collections::{BTreeMap, BTreeSet};

use nara_app::RealTime;
use nara_core::Vec2;
use nara_ecs::{Res, ResMut, Resource};

use crate::{
    AxisValue, ButtonTransitionPhase, GamepadAxis, GamepadInputKind, InputBinding, InputDeviceKind,
    InputEdgeKind, InputFrame, InputSeatId, InputWindowId, PointerState,
    axis::Motion,
    control::{Control, ControlLoss, Device, Sample},
    relative::RelativeInput,
};

use super::{DeviceCalibrationProfile, DeviceCalibrations};

/// Calibrated samples for the current input frame. Action resolution reads this resource.
#[derive(Default, Resource)]
pub struct CalibratedInput {
    gamepads: BTreeMap<PadAddress, PadAxes>,
    pub(crate) edges: Vec<CalibratedEdge>,
    pub(crate) sources: Vec<Option<usize>>,
    navigation: BTreeMap<PadAddress, PadAxes>,
    last_commit: u64,
}

type PadAddress = (InputWindowId, InputSeatId, u64);

pub(crate) enum CalibratedEdge {
    Virtual(usize),
    Control {
        seat: InputSeatId,
        control: Control,
        sample: CalibratedSample,
        consumed: bool,
    },
    Loss(ControlLoss),
    Relative(InputSeatId, Control, Motion),
}

#[derive(Clone, Copy)]
pub(crate) enum CalibratedSample {
    Button(ButtonTransitionPhase),
    Axis(AxisValue, Option<CompanionAxis>),
    Relative(Motion),
}

#[derive(Clone, Copy)]
pub(crate) struct CompanionAxis {
    pub(crate) input: InputBinding,
    pub(crate) value: AxisValue,
    /// A binding containing both components already received this pair on the primary update.
    pub(crate) secondary: bool,
}

#[derive(Default, Clone, Copy)]
struct PadAxes {
    raw: [Option<AxisValue>; 6],
    hardware_deadzones: [f32; 6],
    profile: Option<DeviceCalibrationProfile>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct AxisUpdate {
    value: AxisValue,
    companion: Option<(GamepadAxis, AxisValue)>,
}

struct SamplePreview {
    value: CalibratedSample,
    tentative: CalibrationUpdate,
}
struct CalibrationUpdate {
    address: PadAddress,
    pad: PadAxes,
    previous: AxisUpdate,
    next: AxisUpdate,
}
impl CalibrationUpdate {
    fn commit(self, pads: &mut BTreeMap<PadAddress, PadAxes>) {
        pads.insert(self.address, self.pad);
    }
}
impl SamplePreview {
    fn axis(
        current: Option<&PadAxes>,
        address: PadAddress,
        axis: GamepadAxis,
        value: AxisValue,
        profiles: &DeviceCalibrations,
        hardware: f32,
    ) -> Self {
        let mut pad = current.copied().unwrap_or_default();
        pad.profile = profiles
            .resolve_for_seat(address.1, InputDeviceKind::Gamepad(address.2))
            .copied();
        let previous = pad.sample(axis);
        let index = usize::from(axis.code());
        pad.raw[index] = Some(value);
        pad.hardware_deadzones[index] = hardware;
        let next = pad.sample(axis);
        let companion = next.companion.map(|(axis, value)| CompanionAxis {
            input: InputBinding::GamepadAxis(axis.code()),
            value,
            secondary: false,
        });
        Self {
            value: CalibratedSample::Axis(next.value, companion),
            tentative: CalibrationUpdate {
                address,
                pad,
                previous,
                next,
            },
        }
    }
}
impl PadAxes {
    fn uncalibrated(&self, axis: GamepadAxis) -> AxisValue {
        let index = usize::from(axis.code());
        let value = self.raw[index].unwrap_or_default();
        if value.get().abs() < self.hardware_deadzones[index] {
            AxisValue::ZERO
        } else {
            value
        }
    }

    fn sample(&self, axis: GamepadAxis) -> AxisUpdate {
        use GamepadAxis::{LeftStickX, LeftStickY, LeftZ, RightStickX, RightStickY, RightZ};

        let raw = |axis: GamepadAxis| self.raw[usize::from(axis.code())];
        let raw_value = raw(axis).unwrap_or_default();
        let Some(profile) = self.profile else {
            return AxisUpdate {
                value: self.uncalibrated(axis),
                companion: stick_pair(axis).map(|(_, _, other)| (other, self.uncalibrated(other))),
            };
        };
        if let Some((x, y, other)) = stick_pair(axis) {
            let settings = if x == LeftStickX {
                profile.left_stick
            } else {
                profile.right_stick
            };
            let vector = settings.apply_validated(Vec2::new(
                raw(x).map_or(settings.center_bias.x, AxisValue::get),
                raw(y).map_or(settings.center_bias.y, AxisValue::get),
            ));
            let [x_value, y_value] = vector.to_array().map(axis_value);
            let (value, sibling) = if axis == x {
                (x_value, y_value)
            } else {
                (y_value, x_value)
            };
            return AxisUpdate {
                value,
                companion: Some((other, sibling)),
            };
        }
        let value = match axis {
            LeftZ => profile.left_trigger.apply(raw_value.get()),
            RightZ => profile.right_trigger.apply(raw_value.get()),
            // Only stick and trigger axes have calibration slots.
            LeftStickX
            | LeftStickY
            | RightStickX
            | RightStickY
            | GamepadAxis::DPadX
            | GamepadAxis::DPadY => raw_value.get(),
        };
        AxisUpdate {
            value: axis_value(value),
            companion: None,
        }
    }
}

fn stick_pair(axis: GamepadAxis) -> Option<(GamepadAxis, GamepadAxis, GamepadAxis)> {
    use GamepadAxis::*;
    match axis {
        LeftStickX => Some((LeftStickX, LeftStickY, LeftStickY)),
        LeftStickY => Some((LeftStickX, LeftStickY, LeftStickX)),
        RightStickX => Some((RightStickX, RightStickY, RightStickY)),
        RightStickY => Some((RightStickX, RightStickY, RightStickX)),
        _ => None,
    }
}

fn axis_value(value: f32) -> AxisValue {
    AxisValue::new(value.clamp(-1.0, 1.0)).unwrap_or_default()
}

impl CalibratedInput {
    /// Transforms each calibrated mouse motion sample for its seat. Nonfinite results are ignored.
    /// Use a pure transform because both axis bindings can read the same motion.
    ///
    /// Order the system after [`crate::InputSet::CalibrateInput`] and before
    /// [`crate::InputSet::ResolveActions`] to affect the actions resolved this frame.
    pub fn map_mouse_motion(&mut self, map: impl Fn(InputSeatId, Vec2) -> Vec2) {
        for edge in &mut self.edges {
            if let CalibratedEdge::Relative(seat, control, delta) = edge
                && matches!(control.binding, InputBinding::MouseMotionAxis(_))
            {
                let mapped = map(*seat, delta.finite());
                if mapped.is_finite() {
                    *delta = mapped.into();
                }
            }
        }
    }

    pub(crate) fn clear_gamepads_at(&mut self, window: InputWindowId, seat: InputSeatId) {
        self.navigation
            .retain(|&(w, s, _), _| (w, s) != (window, seat));
        self.gamepads
            .retain(|&(owner, player, _), _| (owner, player) != (window, seat));
    }

    pub(crate) fn clear_frame(&mut self) {
        self.edges.clear();
        self.sources.clear();
    }

    fn observe_axis(
        &mut self,
        address: PadAddress,
        axis: GamepadAxis,
        value: AxisValue,
        consumed: bool,
        profiles: &DeviceCalibrations,
        hardware_deadzone: f32,
    ) -> AxisValue {
        if matches!(axis, GamepadAxis::DPadX | GamepadAxis::DPadY) {
            self.edges
                .push(axis_edge(address, axis, value, None, consumed));
            return value;
        }
        let preview = SamplePreview::axis(
            self.gamepads.get(&address),
            address,
            axis,
            value,
            profiles,
            hardware_deadzone,
        );
        let mut update = preview.tentative;
        if consumed {
            if update.next.value != AxisValue::ZERO && value != AxisValue::ZERO {
                self.edges
                    .push(axis_edge(address, axis, update.next.value, None, true));
                return update.next.value;
            }
            update.pad.raw[usize::from(axis.code())] = None;
            update.next = update.pad.sample(axis);
        }
        if update.pad.profile.is_some() {
            push_update(
                &mut self.edges,
                address,
                axis,
                update.previous,
                update.next,
                consumed,
            );
        } else {
            self.edges
                .push(axis_edge(address, axis, update.next.value, None, consumed));
        }
        let calibrated = update.next.value;
        update.commit(&mut self.gamepads);
        calibrated
    }
    pub(crate) fn preview_navigation(
        &mut self,
        edge: &crate::InputEdge,
        profiles: &DeviceCalibrations,
        hardware: f32,
        claimed: bool,
    ) -> Option<CalibratedSample> {
        if let Some(loss) = ControlLoss::from_edge(edge) {
            self.navigation
                .retain(|&(w, s, p), _| !loss.affects_device(w, s, Device::Gamepad(p)));
        }
        if let InputEdgeKind::Gamepad {
            gamepad,
            kind: GamepadInputKind::Axis { axis, value },
        } = edge.kind
        {
            if matches!(axis, GamepadAxis::DPadX | GamepadAxis::DPadY) {
                return Some(CalibratedSample::Axis(value, None));
            }
            let address = (edge.window, edge.seat, gamepad);
            let preview = SamplePreview::axis(
                self.navigation.get(&address),
                address,
                axis,
                value,
                profiles,
                hardware,
            );
            if !claimed || preview.tentative.next.value == AxisValue::ZERO {
                preview.tentative.commit(&mut self.navigation);
            }
            return Some(preview.value);
        }
        if let Some((_, Sample::Button(phase))) = Control::sample(edge) {
            return Some(CalibratedSample::Button(phase));
        }
        None
    }

    fn refresh_profiles(&mut self, profiles: &DeviceCalibrations) {
        use GamepadAxis::{LeftStickX, LeftZ, RightStickX, RightZ};

        for (&address @ (_, seat, gamepad), pad) in &mut self.gamepads {
            let profile = profiles
                .resolve_for_seat(seat, InputDeviceKind::Gamepad(gamepad))
                .copied();
            if pad.profile == profile {
                continue;
            }
            let axes = [LeftStickX, RightStickX, LeftZ, RightZ];
            let before = axes.map(|axis| pad.sample(axis));
            pad.profile = profile;
            for (axis, previous) in axes.into_iter().zip(before) {
                let update = pad.sample(axis);
                if previous != update {
                    push_update(&mut self.edges, address, axis, previous, update, false);
                }
            }
        }
    }
}

fn axis_edge(
    address: PadAddress,
    axis: GamepadAxis,
    value: AxisValue,
    companion: Option<CompanionAxis>,
    consumed: bool,
) -> CalibratedEdge {
    let (window, seat, gamepad) = address;
    CalibratedEdge::Control {
        seat,
        control: Control {
            window,
            device: Device::Gamepad(gamepad),
            binding: InputBinding::GamepadAxis(axis.code()),
        },
        sample: CalibratedSample::Axis(value, companion),
        consumed,
    }
}

fn push_update(
    edges: &mut Vec<CalibratedEdge>,
    address: PadAddress,
    axis: GamepadAxis,
    previous: AxisUpdate,
    update: AxisUpdate,
    consumed: bool,
) {
    let companion = update.companion.map(|(axis, value)| CompanionAxis {
        input: InputBinding::GamepadAxis(axis.code()),
        value,
        secondary: false,
    });
    edges.push(axis_edge(address, axis, update.value, companion, consumed));
    if let Some((other, value)) = update
        .companion
        .filter(|_| previous.companion != update.companion)
    {
        edges.push(axis_edge(
            address,
            other,
            value,
            Some(CompanionAxis {
                input: InputBinding::GamepadAxis(axis.code()),
                value: update.value,
                secondary: true,
            }),
            consumed,
        ));
    }
}

#[derive(nara_ecs::SystemParam)]
pub(crate) struct CalibrationInputs<'w> {
    frame: ResMut<'w, InputFrame>,
    maps: Res<'w, crate::ActionMaps>,
    actions: Res<'w, crate::ActionState>,
    profiles: Res<'w, DeviceCalibrations>,
    pointers: Res<'w, PointerState>,
    clock: Res<'w, RealTime>,
    output: ResMut<'w, CalibratedInput>,
    #[cfg(feature = "gamepad")]
    gamepads: Option<Res<'w, crate::native_gamepad::GamepadDevices>>,
    controls: Res<'w, crate::VirtualControls>,
}
pub(crate) fn calibrate_input(params: CalibrationInputs<'_>) {
    let CalibrationInputs {
        mut frame,
        maps,
        actions,
        profiles,
        pointers,
        clock,
        mut output,
        #[cfg(feature = "gamepad")]
        gamepads,
        controls,
    } = params;
    if frame.resolved {
        return;
    }
    let output = &mut *output;
    output.clear_frame();
    if frame.edges().is_empty() && output.gamepads.is_empty() {
        return;
    }
    // A prior contribution's raw companion cannot survive a mapping or modal fence.
    let last_commit = output.last_commit;
    if !output.gamepads.is_empty() {
        output.gamepads.retain(|&(_, seat, _), _| {
            maps.barriers
                .get(&seat)
                .is_none_or(|b| b.sequence <= last_commit)
                && maps.get(seat).is_none_or(|m| m.generation.0 <= last_commit)
        });
    }
    output.last_commit = crate::state::next_revision().0;
    if !output.gamepads.is_empty() {
        output.refresh_profiles(&profiles);
        output.sources.resize(output.edges.len(), None);
    }
    if frame.edges().is_empty() {
        return;
    }
    for index in 0..frame.edges().len() {
        let edge = &frame.edges()[index];
        let seat = edge.seat;
        if frame.navigation_sample(index).is_some()
            && maps.consumes_str(seat, crate::NAVIGATION_CONTEXT)
        {
            frame.consume_by(index, crate::InputConsumptionOwner::Ui);
        } else if maps
            .barriers
            .get(&seat)
            .is_some_and(|b| b.sequence >= frame.event_ids[index])
            || maps
                .get(seat)
                .is_some_and(|m| m.generation.0 > frame.event_ids[index])
        {
            frame.consume_by(index, crate::InputConsumptionOwner::System);
        }
    }
    let mut motion = RelativeInput::default();
    for (index, edge) in frame.edges().iter().enumerate() {
        if let Some(loss) = ControlLoss::from_edge(edge) {
            motion.apply_loss(loss);
        } else {
            motion.observe(&frame, index);
        }
    }

    // Resolution follows calibration. Track neutral samples in this batch so a
    // later physical deflection is admitted even when both share a frame.
    let mut recentered = BTreeSet::new();
    for (index, edge) in frame.edges().iter().enumerate() {
        let consumed = frame.is_consumed(index);
        if frame
            .virtual_samples
            .get(&index)
            .is_some_and(|s| controls.current(s))
            && crate::virtual_controls::valid_sequence(
                &maps,
                edge.seat,
                frame.event_id(index).unwrap_or_default(),
            )
        {
            output.edges.push(CalibratedEdge::Virtual(index));
        }
        if let InputEdgeKind::Gamepad {
            gamepad,
            kind: GamepadInputKind::Axis { axis, value },
        } = edge.kind
        {
            #[cfg(feature = "gamepad")]
            let hardware_deadzone = gamepads
                .as_deref()
                .map_or(0.0, |devices| devices.hardware_deadzone(gamepad, axis));
            #[cfg(not(feature = "gamepad"))]
            let hardware_deadzone = 0.0;
            let control = Control::sample(edge).expect("gamepad axis").0;
            let address = (edge.seat, control);
            let suppressed =
                actions.suppressed(edge.seat, control) && !recentered.contains(&address);
            let calibrated = output.observe_axis(
                (edge.window, edge.seat, gamepad),
                axis,
                value,
                consumed || suppressed,
                &profiles,
                hardware_deadzone,
            );
            if suppressed && calibrated == AxisValue::ZERO {
                recentered.insert(address);
            }
        } else if let Some((control, Sample::Button(phase))) = Control::sample(edge) {
            output.edges.push(CalibratedEdge::Control {
                seat: edge.seat,
                control,
                sample: CalibratedSample::Button(phase),
                consumed,
            });
        } else if let Some(loss) = ControlLoss::from_edge(edge) {
            output.gamepads.retain(|&(window, seat, pad), _| {
                !loss.affects_device(window, seat, Device::Gamepad(pad))
            });
            output.edges.push(CalibratedEdge::Loss(loss));
        } else {
            output
                .edges
                .extend(crate::relative::event_controls(&frame, index, &motion).map(
                    |(seat, control, delta)| {
                        let delta = if let InputBinding::MouseMotionAxis(_) = control.binding
                            && let Some(profile) =
                                profiles.resolve_for_seat(seat, InputDeviceKind::KeyboardMouse)
                            && let Device::Pointer(pointer) = control.device
                        {
                            let frame_motion =
                                motion.motion_at(control.window, seat, pointer, &pointers);
                            delta.scaled(profile.pointer.gain(frame_motion, clock.delta_seconds()))
                        } else {
                            delta
                        };
                        CalibratedEdge::Relative(seat, control, delta)
                    },
                ));
        }
        output.sources.resize(output.edges.len(), Some(index));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DeadZoneShape, DeviceCalibrationKey, StickCalibration};

    #[test]
    fn pointer_only_settings_preserve_hardware_deadzone_after_round_trip() {
        use crate::{ActionMaps, InputSettingsModel};
        let mut maps = ActionMaps::default();
        let mut profiles = DeviceCalibrations::default();
        let seat = InputSeatId::PRIMARY;
        let mut edit = InputSettingsModel::from_seat(seat, &maps, &profiles).unwrap();
        edit.set_mouse_sensitivity(2.0).unwrap();
        let saved = edit.overrides().unwrap();
        #[cfg(feature = "serde")]
        let saved = serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        let mut restored =
            InputSettingsModel::from_overrides(maps.primary().unwrap().definition(), saved)
                .unwrap();
        restored.apply(&mut maps, &mut profiles).unwrap();
        #[cfg(feature = "serde")]
        let profiles: DeviceCalibrations =
            serde_json::from_str(&serde_json::to_string(&profiles).unwrap()).unwrap();
        assert_eq!(
            profiles
                .resolve_for_seat(seat, crate::InputDeviceKind::KeyboardMouse)
                .unwrap()
                .pointer
                .sensitivity
                .x,
            2.0
        );
        let address = (InputWindowId::PRIMARY, seat, 1);
        let mut input = CalibratedInput::default();
        let axis = GamepadAxis::LeftStickX;
        input.observe_axis(
            address,
            axis,
            AxisValue::new(0.125).unwrap(),
            false,
            &profiles,
            0.2,
        );
        assert!(input.gamepads[&address].profile.is_none());
        assert_eq!(input.gamepads[&address].sample(axis).value, AxisValue::ZERO);
    }

    #[test]
    fn removing_the_last_profile_restores_each_hardware_deadzone_without_new_samples() {
        use GamepadAxis::{LeftStickX, LeftStickY};

        let mut input = CalibratedInput::default();
        let mut profiles = DeviceCalibrations::default();
        let key = DeviceCalibrationKey::DefaultGamepad;
        let profile = DeviceCalibrationProfile {
            left_stick: StickCalibration {
                shape: DeadZoneShape::Axial,
                ..StickCalibration::default()
            },
            ..DeviceCalibrationProfile::default()
        };
        profiles.set(key, profile).unwrap();
        let address = (InputWindowId::PRIMARY, InputSeatId::PRIMARY, 1);
        let value = AxisValue::new(0.125).unwrap();
        input.observe_axis(address, LeftStickX, value, false, &profiles, 0.2);
        input.observe_axis(address, LeftStickY, value, false, &profiles, 0.1);
        assert_eq!(input.gamepads[&address].sample(LeftStickX).value, value);
        input.clear_frame();

        profiles.remove(key).unwrap();
        input.refresh_profiles(&profiles);
        let [
            CalibratedEdge::Control {
                control,
                sample: CalibratedSample::Axis(filtered, Some(companion)),
                consumed: false,
                ..
            },
        ] = input.edges.as_slice()
        else {
            panic!("expected a calibrated stick update");
        };
        assert_eq!(
            control.binding,
            InputBinding::GamepadAxis(LeftStickX.code())
        );
        assert_eq!(*filtered, AxisValue::ZERO);
        assert_eq!(
            companion.input,
            InputBinding::GamepadAxis(LeftStickY.code())
        );
        assert_eq!(companion.value, value);
    }

    #[test]
    fn borrowed_str_lookup_parity_and_empty_frame_calibration_short_circuit() {
        use crate::{
            ActionBinding, ActionContext, ActionId, ActionMapBuilder, ActionMaps, ActionState,
            BindingId, ConfirmConvention, InputContextLayer, ModalPolicy, NAVIGATION_CONTEXT,
        };
        use nara_ecs::World;

        let seat = InputSeatId::PRIMARY;
        let gameplay = ActionContext::gameplay();
        let navigation = ActionContext::navigation();
        let menu = ActionContext::new("menu").unwrap();
        let mut builder = ActionMapBuilder::default();
        builder
            .declare_context(gameplay.clone(), true)
            .unwrap()
            .declare_context(menu.clone(), false)
            .unwrap()
            .default_navigation()
            .unwrap()
            .bind_with_id(
                BindingId::new("gameplay.jump").unwrap(),
                ActionBinding::key(ActionId::new("jump").unwrap(), crate::KeyCode::Space),
            )
            .unwrap();
        let map = builder.build().unwrap();
        let def = map.definition();

        // binding_slot parity between strongly typed &BindingId and internal &str helper.
        for name in [
            "gameplay.jump",
            "ui.confirm.gamepad.primary",
            "ui.cancel.gamepad.primary",
            "nonexistent.slot",
        ] {
            let owned = BindingId::new(name).unwrap();
            assert_eq!(def.binding_slot(&owned), def.binding_slot_str(name));
        }

        // context_index, is_context_enabled, and pause_policy parity between strongly typed
        // &ActionContext and internal &str helpers.
        for ctx in [&gameplay, &navigation, &menu] {
            assert_eq!(def.context_index(ctx), def.context_index_str(ctx.as_str()));
            assert_eq!(
                map.is_context_enabled(ctx),
                map.is_context_enabled_str(ctx.as_str())
            );
            assert_eq!(map.pause_policy(ctx), map.pause_policy_str(ctx.as_str()));
        }
        assert_eq!(def.context_index_str("unknown.context"), None);
        assert!(!map.is_context_enabled_str("unknown.context"));
        assert_eq!(map.pause_policy_str("unknown.context"), None);

        // confirm_convention, blocked, and consumes parity between &ActionContext and &str helpers.
        let mut maps = ActionMaps::new(map);
        assert_eq!(
            maps.confirm_convention(seat),
            ConfirmConvention::SouthConfirm
        );
        maps.set_confirm_convention(seat, ConfirmConvention::EastConfirm)
            .unwrap();
        assert_eq!(
            maps.confirm_convention(seat),
            ConfirmConvention::EastConfirm
        );
        maps.set_confirm_convention(seat, ConfirmConvention::SouthConfirm)
            .unwrap();
        assert_eq!(
            maps.confirm_convention(seat),
            ConfirmConvention::SouthConfirm
        );

        let token = maps
            .push_context(InputContextLayer::new(
                navigation.clone(),
                100,
                ModalPolicy::ConsumeMatched,
            ))
            .unwrap();
        assert!(maps.consumes(seat, &navigation));
        assert!(maps.consumes_str(seat, NAVIGATION_CONTEXT));
        assert!(!maps.consumes(seat, &gameplay));
        assert!(!maps.consumes_str(seat, ActionContext::GAMEPLAY_NAME));
        assert!(!maps.blocked(seat, &gameplay));
        assert!(!maps.blocked_str(seat, ActionContext::GAMEPLAY_NAME));
        maps.pop_context(token);

        let modal = maps
            .push_context(InputContextLayer::new(
                navigation.clone(),
                200,
                ModalPolicy::BlockLower,
            ))
            .unwrap();
        assert!(maps.blocked(seat, &gameplay));
        assert!(maps.blocked_str(seat, ActionContext::GAMEPLAY_NAME));
        assert!(!maps.blocked(seat, &navigation));
        assert!(!maps.blocked_str(seat, NAVIGATION_CONTEXT));
        maps.pop_context(modal);

        // Steady-state empty-frame calibration clears prior edges and short-circuits
        // without advancing last_commit when no gamepads are tracked.
        let mut world = World::new();
        world.insert_resource(InputFrame::default());
        world.insert_resource(maps);
        world.insert_resource(ActionState::default());
        world.insert_resource(DeviceCalibrations::default());
        world.insert_resource(PointerState::default());
        world.insert_resource(RealTime::default());
        let mut calibrated = CalibratedInput::default();
        calibrated.edges.push(CalibratedEdge::Virtual(0));
        calibrated.sources.push(Some(0));
        calibrated.last_commit = 42;
        world.insert_resource(calibrated);
        world.insert_resource(crate::VirtualControls::default());

        let mut schedule = nara_ecs::Schedule::default();
        schedule.add_systems(calibrate_input);
        schedule.run(&mut world);
        let calibrated = world.resource::<CalibratedInput>();
        assert!(calibrated.edges.is_empty());
        assert!(calibrated.sources.is_empty());
        assert_eq!(calibrated.last_commit, 42);
    }
}
