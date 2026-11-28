use nara::{
    ecs::{DetectChangesMut, bevy_ecs::error::Result as SystemResult},
    input::{GamepadButton, InputBinding, KeyCode},
    prelude::{ChildOf, Entity, World},
    ui::prelude::{
        UiActionId, UiAlign, UiBackAction, UiBorder, UiBrush, UiButton, UiButtonVisuals, UiColor,
        UiColorRole, UiCornerRadii, UiDimension, UiEdges, UiFlexDirection, UiJustify, UiLayer,
        UiNode, UiOptionPicker, UiOverflow, UiRoot, UiRuntimeKey, UiSemanticRole, UiSemantics,
        UiStyle, UiText, UiVisual,
    },
};

use crate::desktop::{
    hud::{AMBER, CONTROL, CYAN, DOMAIN, EDGE, LIGHT, PANEL, SECONDARY},
    settings::{BindingSlot, Settings},
};

mod settings;
#[cfg(test)]
mod tests;

use settings::SettingsView;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Page {
    Title,
    Paused,
    Settings,
    Result { cleared: bool },
}

impl Page {
    const fn key(self) -> &'static str {
        match self {
            Self::Title => "menu-title",
            Self::Paused => "menu-paused",
            Self::Settings => "menu-settings",
            Self::Result { .. } => "menu-result",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingControl {
    Master,
    Sfx,
    Muted,
    WindowMode,
    Bloom,
    Shake,
    Rumble,
    Callsign,
}

pub(super) struct View {
    root: Entity,
    note: Entity,
    sector_picker: Option<Entity>,
    settings: Option<SettingsView>,
}

impl View {
    pub(super) fn mount(
        world: &mut World,
        page: Page,
        settings: &Settings,
        unlocked: bool,
        selected: usize,
        note: &str,
    ) -> SystemResult<Self> {
        let is_title = page == Page::Title;
        let scrim = if is_title { 0.34 } else { 0.56 };
        let root = world
            .spawn((
                UiRoot::new(UiLayer::Modal),
                UiRuntimeKey::new(DOMAIN, page.key())?,
                UiVisual::solid(UiColor::rgba(0.002, 0.006, 0.014, scrim)),
                UiNode::new(
                    UiStyle::fill()
                        .with_align_items(if is_title {
                            UiAlign::Start
                        } else {
                            UiAlign::Center
                        })
                        .with_justify_content(UiJustify::Center)
                        .with_padding(UiEdges::symmetric(32.0, 18.0)?),
                ),
            ))
            .id();

        let view = Self::build(world, root, page, settings, unlocked, selected, note);
        if view.is_err() {
            world.despawn(root);
        }
        view
    }

    fn build(
        world: &mut World,
        root: Entity,
        page: Page,
        settings: &Settings,
        unlocked: bool,
        selected: usize,
        note: &str,
    ) -> SystemResult<Self> {
        let (width, height) = match page {
            Page::Title => (432.0, UiDimension::Auto),
            Page::Settings => (616.0, UiDimension::Px(654.0)),
            _ => (376.0, UiDimension::Auto),
        };
        let panel = world
            .spawn((
                ChildOf(root),
                frame(PANEL, EDGE, 12.0)?,
                UiNode::new(
                    UiStyle::flex()
                        .with_width(UiDimension::Px(width))
                        .with_height(height)
                        .with_max_width(UiDimension::Percent(1.0))
                        .with_max_height(UiDimension::Percent(1.0))
                        .with_min_height(UiDimension::Px(0.0))
                        .with_gap(14.0)
                        .with_padding(UiEdges::all(22.0)?),
                ),
            ))
            .id();

        let mut sector_picker = None;
        let mut settings_view = None;
        let note = match page {
            Page::Title => {
                sector_picker = Some(title(world, panel, unlocked, selected)?);
                status_note(world, panel, note, false)?
            }
            Page::Paused => {
                world.entity_mut(root).insert(UiBackAction::new(
                    UiActionId::new("resume")?,
                    settings.pause_bindings(),
                ));
                heading(world, panel, "Flight paused", 34.0, CYAN)?;
                action(world, panel, "resume", "Resume", true, true)?;
                action(world, panel, "retry", "Restart sector", false, true)?;
                action(world, panel, "settings", "Settings", false, true)?;
                let links = container(world, panel, row().with_gap(10.0));
                action(world, links, "title", "Return to title", false, true)?;
                action(world, links, "quit", "Quit", false, true)?;
                status_note(world, panel, note, false)?
            }
            Page::Settings => {
                world.entity_mut(root).insert(UiBackAction::new(
                    UiActionId::new("back")?,
                    [
                        InputBinding::Key(KeyCode::Escape),
                        InputBinding::GamepadButton(GamepadButton::East.code()),
                    ],
                ));
                settings_view = Some(SettingsView::mount(world, panel, settings)?);
                status_note(world, panel, note, true)?
            }
            Page::Result { cleared } => {
                let (caption, tint) = if cleared {
                    ("Extraction complete", CYAN)
                } else {
                    ("Signal lost", AMBER)
                };
                heading(world, panel, caption, 30.0, tint)?;
                let note = status_note(world, panel, note, false)?;
                if !cleared {
                    action(world, panel, "retry", "Retry sector", true, true)?;
                }
                action(world, panel, "title", "Return to title", cleared, true)?;
                note
            }
        };
        Ok(Self {
            root,
            note,
            sector_picker,
            settings: settings_view,
        })
    }

    pub(super) const fn root(&self) -> Entity {
        self.root
    }

    pub(super) fn setting(&self, target: Entity) -> Option<SettingControl> {
        self.settings.as_ref()?.setting(target)
    }

    pub(super) fn binding(&self, target: Entity) -> Option<BindingSlot> {
        self.settings.as_ref()?.binding(target)
    }

    pub(super) fn selected_sector(&self, world: &World) -> usize {
        self.sector_picker
            .and_then(|picker| world.get::<UiOptionPicker>(picker))
            .map_or(0, |picker| {
                picker.selected.min(picker.options.len().saturating_sub(1))
            })
    }

    pub(super) fn sync(
        &self,
        world: &mut World,
        settings: &Settings,
        note: &str,
        capture: Option<BindingSlot>,
    ) -> SystemResult {
        if let Some(mut label) = world.get_mut::<UiText>(self.note) {
            label.set_if_neq(note_text(note)?);
        }
        if let Some(mut back) = world.get_mut::<UiBackAction>(self.root)
            && back.action.as_str() == "resume"
        {
            let bindings = settings.pause_bindings();
            if back.bindings.as_slice() != bindings.as_slice() {
                back.bindings = bindings.into_iter().collect();
            }
        }
        if let Some(view) = &self.settings {
            view.sync(world, settings, capture)?;
        }
        Ok(())
    }
}

fn title(
    world: &mut World,
    panel: Entity,
    unlocked: bool,
    selected: usize,
) -> SystemResult<Entity> {
    let introduction = container(world, panel, UiStyle::flex().with_gap(4.0));
    heading(world, introduction, "NIGHT RELAY", 42.0, CYAN)?;
    label(
        world,
        introduction,
        "Collect the power cells and reach the extraction gate.",
        16.0,
        SECONDARY,
    )?;

    let start = container(world, panel, row().with_gap(10.0));
    action(world, start, "continue", "Continue", unlocked, unlocked)?;
    action(world, start, "new-run", "New run", !unlocked, true)?;

    let sectors = container(world, panel, UiStyle::flex().with_gap(8.0));
    label(world, sectors, "Select sector", 15.0, LIGHT)?;
    let options: &[&str] = if unlocked {
        &["Sector 1", "Sector 2"]
    } else {
        &["Sector 1"]
    };
    let picker = world
        .spawn((
            ChildOf(sectors),
            UiRuntimeKey::new(DOMAIN, "sector-picker")?,
            UiNode::new(
                UiStyle::flex()
                    .with_height(UiDimension::Px(38.0))
                    .with_flex_shrink(0.0),
            ),
            control_frame()?,
            UiOptionPicker::new(options.iter().copied(), selected.min(options.len() - 1)),
            UiSemantics::new(UiSemanticRole::Button, "Sector")?,
        ))
        .id();
    action(
        world,
        sectors,
        "launch-sector",
        "Launch sector",
        false,
        true,
    )?;
    if !unlocked {
        label(
            world,
            sectors,
            "Clear Sector 1 to unlock Sector 2.",
            14.0,
            AMBER,
        )?;
    }

    let links = container(world, panel, row().with_gap(10.0));
    action(world, links, "settings", "Settings", false, true)?;
    action(world, links, "quit", "Quit", false, true)?;
    Ok(picker)
}

fn status_note(world: &mut World, parent: Entity, note: &str, fixed: bool) -> SystemResult<Entity> {
    let mut style = UiStyle::flex().with_flex_shrink(0.0);
    if fixed {
        style = style
            .with_height(UiDimension::Px(38.0))
            .with_overflow(UiOverflow::Clip);
    }
    Ok(world
        .spawn((
            ChildOf(parent),
            UiRuntimeKey::new(DOMAIN, "menu-note")?,
            UiNode::new(style),
            note_text(note)?,
        ))
        .id())
}

fn note_text(note: &str) -> SystemResult<UiText> {
    Ok(UiText::new(note, 15.0)?.with_brush(UiBrush::Solid(AMBER)))
}

fn container(world: &mut World, parent: Entity, style: UiStyle) -> Entity {
    world.spawn((ChildOf(parent), UiNode::new(style))).id()
}

fn heading(
    world: &mut World,
    parent: Entity,
    text: &str,
    size: f32,
    color: UiColor,
) -> SystemResult {
    world.spawn((
        ChildOf(parent),
        UiRuntimeKey::new(DOMAIN, "menu-heading")?,
        UiText::new(text, size)?.with_brush(UiBrush::Solid(color)),
    ));
    Ok(())
}

fn label(
    world: &mut World,
    parent: Entity,
    text: impl Into<String>,
    size: f32,
    color: UiColor,
) -> SystemResult<Entity> {
    Ok(world
        .spawn((
            ChildOf(parent),
            UiText::new(text, size)?.with_brush(UiBrush::Solid(color)),
        ))
        .id())
}

fn action(
    world: &mut World,
    parent: Entity,
    key: &str,
    caption: &str,
    primary: bool,
    enabled: bool,
) -> SystemResult<Entity> {
    button(
        world,
        parent,
        key,
        UiButton::new(caption, UiActionId::new(key)?, 16.0)?.with_enabled(enabled),
        UiStyle::flex()
            .with_flex_grow(1.0)
            .with_min_width(UiDimension::Px(0.0))
            .with_min_height(UiDimension::Px(42.0))
            .with_padding(UiEdges::symmetric(10.0, 10.0)?),
        primary,
    )
}

fn button(
    world: &mut World,
    parent: Entity,
    key: &str,
    control: UiButton,
    style: UiStyle,
    primary: bool,
) -> SystemResult<Entity> {
    let visual = if primary {
        frame(UiColor::rgba(0.012, 0.104, 0.139, 1.0), CYAN, 6.0)?
    } else {
        control_frame()?
    };
    let states = UiButtonVisuals::new()
        .with_hovered(UiColorRole::Panel, UiColorRole::PrimaryText)
        .with_focused(UiColorRole::Focus, UiColorRole::PrimaryText, 2.0)?;
    Ok(world
        .spawn((
            ChildOf(parent),
            UiRuntimeKey::new(DOMAIN, key)?,
            UiNode::new(style),
            visual,
            states,
            control,
        ))
        .id())
}

fn row() -> UiStyle {
    UiStyle::flex()
        .with_flex_direction(UiFlexDirection::Row)
        .with_align_items(UiAlign::Center)
}

fn control_frame() -> SystemResult<UiVisual> {
    frame(CONTROL, EDGE, 6.0)
}

fn frame(fill: UiColor, edge: UiColor, radius: f32) -> SystemResult<UiVisual> {
    Ok(UiVisual::solid(fill)
        .with_border(UiBorder::new(1.0, UiBrush::Solid(edge))?)
        .with_radii(UiCornerRadii::all(radius)?))
}
