use nara_ecs::{Entity, World, bevy_ecs::hierarchy::Children};
use thiserror::Error;

use crate::kernel::{
    self, UiAuthoringSnapshot, UiAuthoringSnapshotBuilder, UiInteraction, UiKey, UiLimits,
    UiLocalKey, UiRootKey,
};
use crate::{
    UiBorder, UiBrush, UiButton, UiButtonVisuals, UiColorRole, UiImeCaret, UiLayer, UiNode, UiRoot,
    UiRuntimeKey, UiSemanticRole, UiSemantics, UiText, UiTextAlignment, UiVisual,
    text_input::{UiTextInput, project_text_input},
    widgets::{UiBackAction, UiOptionPicker, UiProgressBar, UiScrollView, UiSlider, UiToggle},
};

use super::{
    ProjectedBindings, SurfaceInteraction, UiTargetBinding, UiTargetKind, widget_projection,
};

#[derive(Debug, Error)]
pub(super) enum ProjectionError {
    #[error("UI tree exceeds the node or depth limit")]
    Capacity,
    #[error(transparent)]
    Key(#[from] kernel::UiKeyError),
    #[error(transparent)]
    Node(#[from] kernel::UiAuthoringError),
    #[error(transparent)]
    Style(#[from] kernel::UiStyleError),
}

pub(super) fn project(
    world: &World,
    roots: &[(Entity, UiRoot)],
    source_revision: u64,
    interaction: &SurfaceInteraction,
) -> Result<(UiAuthoringSnapshot, ProjectedBindings), ProjectionError> {
    let mut projection = Projection {
        world,
        interaction,
        bindings: ProjectedBindings::default(),
        remaining: UiLimits::default().max_nodes,
    };
    let mut snapshot = UiAuthoringSnapshotBuilder::new(source_revision);
    for &(entity, root) in roots {
        let Some(node) = world.get::<UiNode>(entity) else {
            continue;
        };
        let key = match world.get::<UiRuntimeKey>(entity) {
            Some(key) => UiRootKey::runtime(key.domain(), key.local())?,
            None => UiRootKey::entity(entity.to_bits()),
        };
        if root.layer() == UiLayer::Modal && world.get::<UiBackAction>(entity).is_some() {
            projection.bindings.back_roots.insert(key.clone(), entity);
        }
        let mut tree = kernel::UiRoot::new(key.clone(), root.layer(), node.style());
        tree.node = projection.node(entity, *node, &key, 0, None)?;
        snapshot = snapshot.with_root(tree);
    }
    Ok((snapshot.build()?, projection.bindings))
}

struct Projection<'a> {
    world: &'a World,
    interaction: &'a SurfaceInteraction,
    bindings: ProjectedBindings,
    remaining: usize,
}

impl Projection<'_> {
    fn node(
        &mut self,
        entity: Entity,
        node: UiNode,
        root: &UiRootKey,
        depth: usize,
        scroll_parent: Option<&UiKey>,
    ) -> Result<kernel::UiNode, ProjectionError> {
        if depth >= UiLimits::default().max_depth || self.remaining == 0 {
            return Err(ProjectionError::Capacity);
        }
        self.remaining -= 1;
        let named = self.world.get::<UiRuntimeKey>(entity);
        let button = self.world.get::<UiButton>(entity);
        let text = self.world.get::<UiText>(entity);
        let semantics = self.world.get::<UiSemantics>(entity);
        let visual = self.world.get::<UiVisual>(entity);
        let widget = if button.is_none() {
            Widget::get(self.world, entity)
        } else {
            None
        };
        let local = if depth > 0 {
            match named {
                Some(key) => Some(UiLocalKey::runtime(key.domain(), key.local())?),
                None if button.is_some()
                    || text.is_some()
                    || semantics.is_some()
                    || widget.is_some() =>
                {
                    Some(UiLocalKey::entity(entity.to_bits()))
                }
                None => None,
            }
        } else {
            None
        };

        let mut projected = kernel::UiNode::new(node.style());
        let mut scroll_key = None;
        if let Some(widget) = widget {
            let key = local.as_ref().map_or_else(
                || UiKey::root(root.clone()),
                |local| UiKey::scoped(root.clone(), local.clone()),
            )?;
            if let Some(parent) = scroll_parent {
                self.bindings
                    .scroll_parents
                    .insert(key.clone(), parent.clone());
            }
            if matches!(widget, Widget::Scroll(_)) {
                scroll_key = Some(key.clone());
            }
            projected = self.widget(projected, entity, key, widget, visual, semantics)?;
        } else if let Some(button) = button {
            let key = local.as_ref().map_or_else(
                || UiKey::root(root.clone()),
                |local| UiKey::scoped(root.clone(), local.clone()),
            )?;
            if let Some(parent) = scroll_parent {
                self.bindings
                    .scroll_parents
                    .insert(key.clone(), parent.clone());
            }
            let binding = UiTargetBinding {
                entity,
                kind: UiTargetKind::Button(button.action().clone()),
            };
            let styles = self
                .world
                .get::<UiButtonVisuals>(entity)
                .copied()
                .unwrap_or_default();
            let (visual, brush) = self
                .interaction
                .button_visuals(&key, &binding, button, styles, visual)?;
            if let Some(caret) = self.world.get::<UiImeCaret>(entity) {
                self.bindings.ime_carets.insert(key.clone(), caret.0);
            }
            self.bindings.targets.insert(key, binding);
            projected = projected
                .with_visual(visual)
                .with_text(
                    kernel::UiText::new(button.label(), button.logical_text_size())?
                        .with_alignment(UiTextAlignment::Center)
                        .with_brush(brush),
                )
                .with_interaction(UiInteraction::focus_target().with_enabled(button.enabled()))
                .with_semantics(
                    kernel::UiSemantics::new(UiSemanticRole::Button, button.label())?
                        .with_action(button.action().clone())?,
                );
        } else {
            if let Some(visual) = visual {
                projected = projected.with_visual(visual.kernel());
            }
            if let Some(text) = text {
                projected = projected.with_text(text.kernel());
            }
            if let Some(semantics) = semantics {
                projected = projected.with_semantics(semantics.kernel());
            }
        }
        if let Some(local) = local {
            projected = projected.with_key(local);
        }
        self.remaining = self
            .remaining
            .checked_sub(projected.children.len())
            .ok_or(ProjectionError::Capacity)?;
        let scroll_parent = scroll_key.as_ref().or(scroll_parent);
        if let Some(children) = self.world.get::<Children>(entity) {
            for &child in children.iter() {
                if self.world.get::<UiRoot>(child).is_none()
                    && let Some(node) = self.world.get::<UiNode>(child)
                {
                    projected = projected.with_child(self.node(
                        child,
                        *node,
                        root,
                        depth + 1,
                        scroll_parent,
                    )?);
                }
            }
        }
        Ok(projected)
    }

    fn widget(
        &mut self,
        mut node: kernel::UiNode,
        entity: Entity,
        key: UiKey,
        widget: Widget<'_>,
        visual: Option<&UiVisual>,
        semantics: Option<&UiSemantics>,
    ) -> Result<kernel::UiNode, ProjectionError> {
        let visual = visual.map(UiVisual::kernel);
        let (kind, interaction) = match widget {
            Widget::Progress(_) => (None, UiInteraction::default()),
            Widget::Toggle(toggle) => (
                Some(UiTargetKind::Toggle),
                UiInteraction::focus_target().with_enabled(toggle.enabled),
            ),
            Widget::Slider(slider) => (
                Some(UiTargetKind::Slider),
                UiInteraction::focus_target().with_enabled(slider.interactive()),
            ),
            Widget::Option(picker) => (
                Some(UiTargetKind::OptionPicker),
                UiInteraction::focus_target().with_enabled(picker.interactive()),
            ),
            Widget::Text(field) => (
                Some(UiTargetKind::TextInput),
                UiInteraction::focus_target().with_enabled(field.enabled),
            ),
            Widget::Scroll(_) => (Some(UiTargetKind::ScrollView), UiInteraction::hit_target()),
        };
        let binding = kind.map(|kind| UiTargetBinding { entity, kind });
        let state = widget_projection::State::new(
            self.interaction,
            &key,
            binding.as_ref(),
            interaction.enabled(),
        );
        let description = match widget {
            Widget::Progress(progress) => {
                node = widget_projection::progress(node, visual, progress)?;
                Some((
                    UiSemanticRole::Status,
                    label_or(progress.label.as_deref().unwrap_or(""), "Progress"),
                    format!("{:.0}%", progress.fraction() * 100.0),
                ))
            }
            Widget::Toggle(toggle) => {
                node = widget_projection::toggle(node, visual, toggle, state)?;
                Some((
                    UiSemanticRole::Button,
                    label_or(&toggle.label, "Toggle"),
                    toggle.checked.to_string(),
                ))
            }
            Widget::Slider(slider) => {
                node = widget_projection::slider(node, visual, slider, state)?;
                Some((
                    UiSemanticRole::Button,
                    "Slider",
                    slider.displayed_value().to_string(),
                ))
            }
            Widget::Option(picker) => {
                let label = picker.current().and_then(|index| picker.options.get(index));
                node = widget_projection::option(node, visual, label.map(String::as_str), state)?;
                Some((
                    UiSemanticRole::Button,
                    "Option",
                    label.cloned().unwrap_or_default(),
                ))
            }
            Widget::Text(field) => {
                if let Some(visual) = visual {
                    node = node.with_visual(visual);
                }
                let (text, caret) = project_text_input(self.world, entity, node, state.focused)?;
                node = text;
                if let Some(caret) =
                    caret.or_else(|| self.world.get::<UiImeCaret>(entity).map(|caret| caret.0))
                {
                    self.bindings.ime_carets.insert(key.clone(), caret);
                }
                Some((
                    UiSemanticRole::TextInput,
                    label_or(&field.placeholder, "Text input"),
                    field.value.clone(),
                ))
            }
            Widget::Scroll(scroll) => {
                node = widget_projection::scroll(node, visual, scroll);
                None
            }
        };
        if let Some((role, label, value)) = description {
            let description = match semantics {
                Some(semantics) => semantics.kernel(),
                None => kernel::UiSemantics::new(role, label)?,
            };
            node = node.with_semantics(description.with_value(value)?);
        } else if let Some(semantics) = semantics {
            node = node.with_semantics(semantics.kernel());
        }
        if let Some(binding) = binding {
            self.bindings.targets.insert(key, binding);
        }
        for (index, child) in node
            .children
            .iter_mut()
            .filter(|child| child.key.is_none() && child.requires_key())
            .enumerate()
        {
            let fragment = u8::try_from(index).map_err(|_| ProjectionError::Capacity)?;
            child.key = Some(UiLocalKey::widget_fragment(entity.to_bits(), fragment));
        }
        Ok(node.with_interaction(interaction))
    }
}

#[derive(Clone, Copy)]
enum Widget<'a> {
    Progress(&'a UiProgressBar),
    Toggle(&'a UiToggle),
    Slider(UiSlider),
    Option(&'a UiOptionPicker),
    Text(&'a UiTextInput),
    Scroll(UiScrollView),
}

impl<'a> Widget<'a> {
    fn get(world: &'a World, entity: Entity) -> Option<Self> {
        world
            .get::<UiTextInput>(entity)
            .map(Self::Text)
            .or_else(|| world.get::<UiToggle>(entity).map(Self::Toggle))
            .or_else(|| world.get::<UiSlider>(entity).copied().map(Self::Slider))
            .or_else(|| world.get::<UiOptionPicker>(entity).map(Self::Option))
            .or_else(|| world.get::<UiScrollView>(entity).copied().map(Self::Scroll))
            .or_else(|| world.get::<UiProgressBar>(entity).map(Self::Progress))
    }
}

fn label_or<'a>(label: &'a str, default: &'a str) -> &'a str {
    if label.trim().is_empty() {
        default
    } else {
        label
    }
}

impl SurfaceInteraction {
    fn button_visuals(
        &self,
        key: &UiKey,
        binding: &UiTargetBinding,
        button: &UiButton,
        styles: UiButtonVisuals,
        visual: Option<&UiVisual>,
    ) -> Result<(kernel::UiVisual, UiBrush), kernel::UiStyleError> {
        let matches = |target: &super::UiTarget| &target.key == key && &target.binding == binding;
        let hovered = self.hovered.as_ref().is_some_and(matches);
        let focused = button.enabled()
            && self.show_focus_ring()
            && self.focused.as_ref().is_some_and(matches);
        let pressed = hovered && self.pressed_target().is_some_and(matches);
        let (background, text) = if !button.enabled() {
            (Some(styles.disabled_background()), styles.disabled_text())
        } else if pressed {
            (Some(styles.pressed_background()), styles.pressed_text())
        } else if hovered {
            (Some(styles.hovered_background()), styles.hovered_text())
        } else {
            (None, styles.normal_text())
        };
        let mut visual = visual.map_or_else(
            || kernel::UiVisual::role(UiColorRole::Surface),
            UiVisual::kernel,
        );
        if let Some(background) = background {
            visual = visual.with_background(UiBrush::Role(background));
        }
        if focused {
            visual = visual.with_border(UiBorder::new(
                styles.focus_border_width(),
                UiBrush::Role(styles.focused_border()),
            )?);
        }
        let text = if focused && !pressed {
            styles.focused_text()
        } else {
            text
        };
        Ok((visual, UiBrush::Role(text)))
    }
}
