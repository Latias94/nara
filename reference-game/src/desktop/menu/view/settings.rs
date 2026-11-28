use nara::{
    ecs::{DetectChangesMut, bevy_ecs::error::Result as SystemResult},
    prelude::{ChildOf, Entity, World},
    ui::prelude::{
        UiActionId, UiAlign, UiBrush, UiButton, UiDimension, UiEdges, UiJustify, UiNode,
        UiOptionPicker, UiRuntimeKey, UiScrollView, UiSemanticRole, UiSemantics, UiSlider, UiStyle,
        UiText, UiTextAlignment, UiTextInput, UiToggle,
    },
};

use crate::desktop::settings::{
    BindDevice, BindingSlot, CALLSIGN_MAX_CHARS, ControlAction, Settings,
};

use super::{
    CYAN, DOMAIN, LIGHT, SECONDARY, SettingControl, action, button, container, control_frame,
    heading, label, row,
};

pub(super) struct SettingsView {
    master: Volume,
    sfx: Volume,
    muted: Entity,
    window_mode: Entity,
    bloom: Entity,
    shake: Entity,
    rumble: Entity,
    callsign: Entity,
    bindings: Vec<(Entity, BindingSlot)>,
}

impl SettingsView {
    pub(super) fn mount(
        world: &mut World,
        panel: Entity,
        settings: &Settings,
    ) -> SystemResult<Self> {
        let header = container(
            world,
            panel,
            row()
                .with_justify_content(UiJustify::SpaceBetween)
                .with_flex_shrink(0.0)
                .with_gap(10.0),
        );
        heading(world, header, "Settings", 32.0, CYAN)?;
        button(
            world,
            header,
            "back",
            UiButton::new("Back", UiActionId::new("back")?, 16.0)?,
            UiStyle::flex()
                .with_min_width(UiDimension::Px(88.0))
                .with_min_height(UiDimension::Px(40.0))
                .with_flex_shrink(0.0)
                .with_padding(UiEdges::symmetric(10.0, 8.0)?),
            false,
        )?;

        let scroll = world
            .spawn((
                ChildOf(panel),
                UiRuntimeKey::new(DOMAIN, "settings-scroll")?,
                UiNode::new(
                    UiStyle::flex()
                        .with_height(UiDimension::Px(0.0))
                        .with_flex_grow(1.0)
                        .with_min_height(UiDimension::Px(0.0)),
                ),
                UiScrollView::default(),
            ))
            .id();
        let content = container(
            world,
            scroll,
            UiStyle::flex()
                .with_gap(20.0)
                .with_flex_shrink(0.0)
                .with_padding(UiEdges::new(1.0, 16.0, 3.0, 8.0)?),
        );

        let audio = section(world, content, "Audio")?;
        let master = Volume::mount(world, audio, "master", "Master volume", settings.master)?;
        let sfx = Volume::mount(world, audio, "sfx", "Effects volume", settings.sfx)?;
        let muted = toggle(world, audio, "muted", "Mute audio", settings.muted)?;

        let video = section(world, content, "Video")?;
        let window_row = container(world, video, row().with_gap(12.0));
        let window_label = label(world, window_row, "Window mode", 16.0, LIGHT)?;
        world.entity_mut(window_label).insert(UiNode::new(
            UiStyle::flex().with_width(UiDimension::Percent(0.30)),
        ));
        let window_mode = world
            .spawn((
                ChildOf(window_row),
                UiRuntimeKey::new(DOMAIN, "window-mode")?,
                UiNode::new(control_style().with_flex_grow(1.0)),
                UiOptionPicker::new(["Windowed", "Borderless"], usize::from(settings.borderless)),
                control_frame()?,
                UiSemantics::new(UiSemanticRole::Button, "Window mode")?,
            ))
            .id();
        let bloom = toggle(world, video, "bloom", "Bloom", settings.bloom)?;
        let shake = toggle(world, video, "shake", "Camera shake", settings.shake)?;

        let controls = section(world, content, "Controls")?;
        let rumble = toggle(
            world,
            controls,
            "rumble",
            "Controller vibration",
            settings.rumble,
        )?;
        let bindings = binding_rows(world, controls, settings)?;
        action(
            world,
            controls,
            "reset-defaults",
            "Restore default bindings",
            false,
            true,
        )?;

        let profile = section(world, content, "Callsign")?;
        let callsign = world
            .spawn((
                ChildOf(profile),
                UiRuntimeKey::new(DOMAIN, "callsign")?,
                UiNode::new(control_style().with_padding(UiEdges::symmetric(10.0, 7.0)?)),
                UiTextInput {
                    value: settings.callsign.clone(),
                    placeholder: "Callsign".into(),
                    max_chars: Some(CALLSIGN_MAX_CHARS),
                    ..UiTextInput::default()
                },
                control_frame()?,
            ))
            .id();

        Ok(Self {
            master,
            sfx,
            muted,
            window_mode,
            bloom,
            shake,
            rumble,
            callsign,
            bindings,
        })
    }

    pub(super) fn setting(&self, target: Entity) -> Option<SettingControl> {
        [
            (self.master.slider, SettingControl::Master),
            (self.sfx.slider, SettingControl::Sfx),
            (self.muted, SettingControl::Muted),
            (self.window_mode, SettingControl::WindowMode),
            (self.bloom, SettingControl::Bloom),
            (self.shake, SettingControl::Shake),
            (self.rumble, SettingControl::Rumble),
            (self.callsign, SettingControl::Callsign),
        ]
        .into_iter()
        .find_map(|(entity, control)| (entity == target).then_some(control))
    }

    pub(super) fn binding(&self, target: Entity) -> Option<BindingSlot> {
        self.bindings
            .iter()
            .find_map(|&(entity, slot)| (entity == target).then_some(slot))
    }

    pub(super) fn sync(
        &self,
        world: &mut World,
        settings: &Settings,
        capture: Option<BindingSlot>,
    ) -> SystemResult {
        self.master.sync(world, settings.master)?;
        self.sfx.sync(world, settings.sfx)?;
        for (entity, checked) in [
            (self.muted, settings.muted),
            (self.bloom, settings.bloom),
            (self.shake, settings.shake),
            (self.rumble, settings.rumble),
        ] {
            if let Some(mut toggle) = world.get_mut::<UiToggle>(entity)
                && toggle.checked != checked
            {
                toggle.checked = checked;
            }
        }
        let selected = usize::from(settings.borderless);
        if let Some(mut picker) = world.get_mut::<UiOptionPicker>(self.window_mode)
            && picker.selected != selected
        {
            picker.selected = selected;
        }
        if let Some(mut field) = world.get_mut::<UiTextInput>(self.callsign)
            && field.value != settings.callsign
        {
            field.value.clone_from(&settings.callsign);
        }
        for &(entity, slot) in &self.bindings {
            let caption = match (capture == Some(slot), slot.device) {
                (true, BindDevice::Keyboard) => "Press a key…".into(),
                (true, BindDevice::Gamepad) => "Press a button…".into(),
                (false, _) => settings.binding_label(slot),
            };
            if let Some(mut button) = world.get_mut::<UiButton>(entity)
                && button.label() != caption
            {
                *button =
                    UiButton::new(caption, button.action().clone(), button.logical_text_size())?
                        .with_enabled(button.enabled());
            }
        }
        Ok(())
    }
}

struct Volume {
    slider: Entity,
    readout: Entity,
}

impl Volume {
    fn mount(
        world: &mut World,
        parent: Entity,
        key: &str,
        title: &str,
        value: f32,
    ) -> SystemResult<Self> {
        let line = container(world, parent, row().with_gap(12.0));
        let name = label(world, line, title, 16.0, LIGHT)?;
        world.entity_mut(name).insert(UiNode::new(
            UiStyle::flex().with_width(UiDimension::Percent(0.30)),
        ));
        let slider = world
            .spawn((
                ChildOf(line),
                UiRuntimeKey::new(DOMAIN, key)?,
                UiNode::new(control_style().with_flex_grow(1.0)),
                UiSlider {
                    step: Some(0.05),
                    ..UiSlider::new(value, 0.0, 1.0)
                },
                control_frame()?,
                UiSemantics::new(UiSemanticRole::Button, title)?,
            ))
            .id();
        let readout = world
            .spawn((
                ChildOf(line),
                UiNode::new(
                    UiStyle::flex()
                        .with_width(UiDimension::Px(44.0))
                        .with_flex_shrink(0.0),
                ),
                volume_text(value)?,
            ))
            .id();
        Ok(Self { slider, readout })
    }

    fn sync(&self, world: &mut World, value: f32) -> SystemResult {
        if let Some(mut slider) = world.get_mut::<UiSlider>(self.slider)
            && slider.value != value
        {
            slider.value = value;
        }
        if let Some(mut text) = world.get_mut::<UiText>(self.readout) {
            text.set_if_neq(volume_text(value)?);
        }
        Ok(())
    }
}

fn volume_text(value: f32) -> SystemResult<UiText> {
    Ok(UiText::new(format!("{:.0}%", value * 100.0), 15.0)?
        .with_alignment(UiTextAlignment::End)
        .with_brush(UiBrush::Solid(SECONDARY)))
}

fn section(world: &mut World, parent: Entity, title: &str) -> SystemResult<Entity> {
    let section = container(world, parent, UiStyle::flex().with_gap(8.0));
    label(world, section, title, 20.0, CYAN)?;
    Ok(section)
}

fn toggle(
    world: &mut World,
    parent: Entity,
    key: &str,
    name: &str,
    checked: bool,
) -> SystemResult<Entity> {
    Ok(world
        .spawn((
            ChildOf(parent),
            UiRuntimeKey::new(DOMAIN, key)?,
            UiNode::new(control_style()),
            UiToggle::new(name, checked),
            control_frame()?,
        ))
        .id())
}

fn control_style() -> UiStyle {
    UiStyle::flex()
        .with_height(UiDimension::Px(36.0))
        .with_min_width(UiDimension::Px(0.0))
}

fn binding_rows(
    world: &mut World,
    parent: Entity,
    settings: &Settings,
) -> SystemResult<Vec<(Entity, BindingSlot)>> {
    let names = container(world, parent, row().with_gap(8.0));
    container(world, names, binding_name_style());
    for name in ["Keyboard", "Gamepad"] {
        world.spawn((
            ChildOf(names),
            UiNode::new(binding_value_style()),
            UiText::new(name, 14.0)?
                .with_alignment(UiTextAlignment::Center)
                .with_brush(UiBrush::Solid(SECONDARY)),
        ));
    }

    let rebind = UiActionId::new("rebind")?;
    let mut bindings = Vec::new();
    for action in ControlAction::ALL {
        let entry = container(world, parent, row().with_gap(8.0));
        world.spawn((
            ChildOf(entry),
            UiNode::new(binding_name_style()),
            UiText::new(action.label(), 15.0)?.with_brush(UiBrush::Solid(LIGHT)),
        ));
        let name = match action {
            ControlAction::Up => "up",
            ControlAction::Down => "down",
            ControlAction::Left => "left",
            ControlAction::Right => "right",
            ControlAction::Restart => "restart",
            ControlAction::Pause => "pause",
        };
        for (device, tag) in [
            (BindDevice::Keyboard, "keyboard"),
            (BindDevice::Gamepad, "gamepad"),
        ] {
            let slot = BindingSlot { action, device };
            let entity = button(
                world,
                entry,
                &format!("rebind-{name}-{tag}"),
                UiButton::new(settings.binding_label(slot), rebind.clone(), 14.0)?,
                binding_value_style()
                    .with_min_height(UiDimension::Px(34.0))
                    .with_padding(UiEdges::symmetric(4.0, 7.0)?),
                false,
            )?;
            bindings.push((entity, slot));
        }
    }
    Ok(bindings)
}

fn binding_name_style() -> UiStyle {
    UiStyle::flex().with_width(UiDimension::Percent(0.30))
}

fn binding_value_style() -> UiStyle {
    UiStyle::flex()
        .with_width(UiDimension::Px(0.0))
        .with_min_width(UiDimension::Px(0.0))
        .with_flex_grow(1.0)
        .with_align_self(UiAlign::Center)
}
