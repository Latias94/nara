//! Fret retains the shell. The list, inline controls and shaped line keep their own handles.
use super::*;
use nara::ui::{
    CollectionConfig, CollectionFrame, CollectionRevision, DialogueBinding, DialogueMotion,
    DialoguePresentation, DialoguePresentationId, DialogueReveal, DialogueRichContent,
    PromptCatalog, UiCollection, UiCollectionError, UiCollectionSource,
    core::{
        NodeId,
        layout::ViewportMetrics,
        text::{RichInlineBinding, RichTokenVisual},
    },
    render::Color as Ink,
};

const ROW: f32 = 32.;
const VISIBLE: usize = 5;
const LINES: [&str; 2] = [
    "夜间航路  •  Follow the amber lights →",
    "星间中继  •  Signal received →",
];

// Keys are stable quest numbers. No allocation or scan of the full log is needed.
struct Quests;
impl UiCollectionSource for Quests {
    type Key = usize;
    type Row = &'static str;
    fn revision(&self) -> CollectionRevision {
        CollectionRevision::default()
    }
    fn len(&self) -> usize {
        3200
    }
    fn key_at(&self, index: usize) -> Option<usize> {
        (index < self.len()).then_some(index)
    }
    fn index_of(&self, key: &usize) -> Option<usize> {
        self.key_at(*key)
    }
    fn row_revision(&self, _: &usize) -> u64 {
        0
    }
    fn project(&self, _: usize, key: &usize) -> Result<Self::Row, UiCollectionError> {
        const JOBS: [&str; 8] = [
            "Chart the ice shelf",
            "Restore the uplink",
            "Trace the echo",
            "Recover the probe",
            "Light the beacon",
            "Survey the ridge",
            "Find the courier",
            "Map the night sky",
        ];
        Ok(JOBS[key % JOBS.len()])
    }
}

fn node(doc: &UiDocument, key: &str) -> SystemResult<NodeId> {
    doc.tree()
        .find_by_key(doc.root(), key)
        .ok_or_else(|| format!("missing menu node {key}").into())
}

#[derive(Resource)]
pub(super) struct Panel {
    list: UiCollection<usize>,
    pub frame: CollectionFrame,
    pub selected: usize,
    offset: f32,
    key_held: i32,
    dpad_held: i32,
    stick_held: i32,
    repeat: f32,
    wheel: f32,
    pub family: Option<PromptFamily>,
    dialogue: Option<DialogueBinding>,
    line: usize,
    elapsed: f32,
    tick: Handle<AudioClip>,
}

fn begin(doc: &mut UiDocument, line: usize) -> SystemResult<DialogueBinding> {
    Ok(doc.begin_dialogue(
        node(doc, "line")?,
        &DialoguePresentation {
            identity: DialoguePresentationId(line as u64),
            speaker: Some("Orion".into()),
            body: DialogueRichContent::plain(LINES[line]),
            choices: vec![],
            reveal: DialogueReveal::Steps(0),
            motion: DialogueMotion::None,
        },
    )?)
}

impl Panel {
    pub fn mount(doc: &mut UiDocument, tick: Handle<AudioClip>) -> SystemResult<Self> {
        doc.prepare(ViewportMetrics::new([640., 400.]), 1., 0.)?;
        let list = doc.attach_collection(
            node(doc, "quests")?,
            CollectionConfig {
                row_height: ROW.into(),
                viewport: f64::from(ROW) * VISIBLE as f64,
                overscan: 1,
                padding: 6.,
                text_color: Ink::from_srgb8(229, 242, 252, 255),
                ..Default::default()
            },
        )?;
        Ok(Self {
            list,
            frame: CollectionFrame::default(),
            selected: 0,
            offset: 0.,
            key_held: 0,
            dpad_held: 0,
            stick_held: 0,
            repeat: 0.,
            wheel: 0.,
            family: None,
            dialogue: Some(begin(doc, 0)?),
            line: 0,
            elapsed: 0.,
            tick,
        })
    }
    fn held_direction(&self) -> i32 {
        if self.key_held != 0 {
            self.key_held
        } else if self.dpad_held != 0 {
            self.dpad_held
        } else {
            self.stick_held
        }
    }
    fn move_by(&mut self, delta: i32) {
        self.selected = self
            .selected
            .saturating_add_signed(delta as isize)
            .min(Quests.len() - 1);
    }
    pub fn progress(&self) -> (usize, usize) {
        self.dialogue
            .as_ref()
            .map_or((0, 0), |d| (d.visible_steps(), d.steps()))
    }
    fn reveal(&mut self, doc: &mut UiDocument, dt: f32, advance: bool) -> SystemResult {
        let (visible, total) = self.progress();
        if advance && visible == total {
            if let Some(binding) = self.dialogue.take() {
                binding.finish(doc)?;
            }
            self.line = (self.line + 1) % LINES.len();
            self.elapsed = 0.;
            self.dialogue = Some(begin(doc, self.line)?);
        } else if visible < total {
            self.elapsed += dt;
            let steps = if advance {
                total
            } else {
                (self.elapsed * 15.) as usize
            };
            if steps != visible
                && let Some(binding) = &mut self.dialogue
            {
                binding.update(doc, DialogueReveal::Steps(steps))?;
            }
        }
        Ok(())
    }
}

// Own vertical motion, leaving Tab, shoulders, confirm and the text editor to Fret.
pub(super) fn scroll(
    mut input: ResMut<InputFrame>,
    seat: Res<UiInputSeat>,
    id: Res<MenuDocument>,
    ui: NonSend<Ui>,
    mut panel: ResMut<Panel>,
) {
    use ButtonTransitionPhase::Pressed;
    let typing = ui.document(id.0).is_some_and(|doc| {
        doc.tree().focused().and_then(|n| doc.tree().key(n)) == Some("callsign")
    });
    for i in 0..input.edges().len() {
        let edge = &input.edges()[i];
        if edge.seat != seat.0 || input.is_consumed(i) {
            continue;
        }
        if typing && matches!(edge.kind, InputEdgeKind::Key { phase: Pressed, .. }) {
            continue;
        }
        let prev_held = panel.held_direction();
        let step_dir = match edge.kind {
            InputEdgeKind::Gamepad {
                kind:
                    GamepadInputKind::Axis {
                        axis: GamepadAxis::LeftStickY,
                        value,
                    },
                ..
            } => {
                let y = value.get();
                let threshold = if panel.stick_held == 0 { 0.6 } else { 0.4 };
                let direction = if y.abs() < threshold {
                    0
                } else {
                    -y.signum() as i32
                };
                if direction == panel.stick_held {
                    input.consume(i);
                    continue;
                }
                panel.stick_held = direction;
                direction
            }
            InputEdgeKind::Key {
                key: KeyCode::ArrowDown,
                phase,
            } => {
                let d = i32::from(phase == Pressed);
                panel.key_held = if d != 0 {
                    d
                } else if panel.key_held > 0 {
                    0
                } else {
                    panel.key_held
                };
                d
            }
            InputEdgeKind::Key {
                key: KeyCode::ArrowUp,
                phase,
            } => {
                let d = -i32::from(phase == Pressed);
                panel.key_held = if d != 0 {
                    d
                } else if panel.key_held < 0 {
                    0
                } else {
                    panel.key_held
                };
                d
            }
            InputEdgeKind::Gamepad {
                kind:
                    GamepadInputKind::Button {
                        button: GamepadButton::DPadDown,
                        phase,
                    },
                ..
            } => {
                let d = i32::from(phase == Pressed);
                panel.dpad_held = if d != 0 {
                    d
                } else if panel.dpad_held > 0 {
                    0
                } else {
                    panel.dpad_held
                };
                d
            }
            InputEdgeKind::Gamepad {
                kind:
                    GamepadInputKind::Button {
                        button: GamepadButton::DPadUp,
                        phase,
                    },
                ..
            } => {
                let d = -i32::from(phase == Pressed);
                panel.dpad_held = if d != 0 {
                    d
                } else if panel.dpad_held < 0 {
                    0
                } else {
                    panel.dpad_held
                };
                d
            }
            InputEdgeKind::Wheel { delta, unit, .. } => {
                panel.wheel -= delta.y
                    / if unit == MouseWheelUnit::Lines {
                        1.
                    } else {
                        ROW
                    };
                let rows = panel.wheel.trunc() as i32;
                panel.wheel -= rows as f32;
                panel.move_by(rows);
                input.consume(i);
                continue;
            }
            InputEdgeKind::Window(InputWindowEvent::Focused(false)) => {
                panel.key_held = 0;
                continue;
            }
            InputEdgeKind::Gamepad {
                kind: GamepadInputKind::Disconnected,
                ..
            } => {
                panel.dpad_held = 0;
                panel.stick_held = 0;
                continue;
            }
            _ => continue,
        };
        input.consume(i);
        let merged = panel.held_direction();
        if merged != prev_held {
            panel.repeat = 0.28;
        }
        panel.move_by(step_dir);
    }
}

pub(super) fn present(
    mut panel: ResMut<Panel>,
    mut menu: ResMut<Menu>,
    mut ui: NonSendMut<Ui>,
    id: Res<MenuDocument>,
    time: Res<VirtualTime>,
    actions: Res<ActionState>,
    mut commands: Commands,
) -> SystemResult {
    let Some(mut doc) = ui.document_mut(id.0) else {
        return Ok(());
    };
    let dt = time.delta_seconds();
    let advance =
        actions.just_pressed("advance") && doc.tree().focused() != Some(node(&doc, "callsign")?);
    panel.reveal(&mut doc, dt, advance)?;
    let held = panel.held_direction();
    if held != 0 {
        panel.repeat -= dt;
        if panel.repeat <= 0. {
            panel.move_by(held);
            panel.repeat = 0.075;
        }
    }
    let activation = doc.drain_collection_activations().last();
    if let Some(hit) = activation
        && let Ok(lease) = panel.list.resolve_activation(&doc, &Quests, hit)
    {
        panel.selected = lease.key;
    }
    let selected = panel.selected;
    let focus = doc.tree().focused();
    let list_has_focus = focus.is_some_and(|n| {
        n == panel.list.viewport()
            || doc.tree().parent(n).and_then(|p| doc.tree().parent(p))
                == Some(panel.list.viewport())
    });
    let target = selected
        .saturating_sub(VISIBLE / 2)
        .min(Quests.len() - VISIBLE) as f32
        * ROW;
    let distance = target - panel.offset;
    panel.offset = if distance.abs() > ROW * 3. || distance.abs() < 0.5 {
        target
    } else {
        panel.offset + distance * (1. - (-26. * dt).exp())
    };
    // Keep the selection inside the viewport even during rapid wheel input.
    let top = selected as f32 * ROW;
    let offset = panel
        .offset
        .round()
        .clamp(top - (VISIBLE - 1) as f32 * ROW, top);
    let frame = panel
        .list
        .project(&mut doc, &Quests, offset.into(), |key, title| {
            format!("  {:04}     {title}", key + 1)
        })?;
    if list_has_focus
        && menu.selected != selected as u32 + 1
        && let Some(row) = panel.list.node(&selected)
    {
        doc.set_focus(Some(row));
    }
    if frame != panel.frame {
        panel.frame = frame;
    }
    let cursor = top - offset;
    if menu.cursor != cursor {
        menu.cursor = cursor;
    }
    if menu.selected != selected as u32 + 1 || advance {
        if menu.selected != 0 {
            commands.spawn(AudioPlayer::one_shot(panel.tick));
        }
        menu.selected = selected as u32 + 1;
        menu.position = format!("{} / {}", selected + 1, Quests.len());
    }
    Ok(())
}

pub(super) fn prompts(
    mut ui: NonSendMut<Ui>,
    id: Res<MenuDocument>,
    maps: Res<ActionMaps>,
    active: Res<ActiveInputDevice>,
    #[cfg(all(
        feature = "gamepad",
        any(
            windows,
            target_os = "linux",
            target_os = "macos",
            all(target_arch = "wasm32", target_os = "unknown")
        )
    ))]
    gamepads: Option<Res<GamepadDevices>>,
    seat: Res<UiInputSeat>,
    mut panel: ResMut<Panel>,
) -> SystemResult {
    let resolver = PromptResolver::new(&maps, &active);
    #[cfg(all(
        feature = "gamepad",
        any(
            windows,
            target_os = "linux",
            target_os = "macos",
            all(target_arch = "wasm32", target_os = "unknown")
        )
    ))]
    let resolver = if let Some(devices) = gamepads.as_deref() {
        resolver.with_gamepads(devices)
    } else {
        resolver
    };
    let resolved_family = resolver.family(seat.0);
    let family = match resolved_family {
        PromptFamily::KeyboardMouse
        | PromptFamily::Xbox
        | PromptFamily::PlayStation
        | PromptFamily::Nintendo => resolved_family,
        _ => PromptFamily::Xbox,
    };
    if panel.family == Some(family) && !maps.is_changed() {
        return Ok(());
    }
    let Some(mut doc) = ui.document_mut(id.0) else {
        return Ok(());
    };
    let mut catalog = PromptCatalog::default();
    for (key, label, action, context) in [
        (
            "confirm",
            "Confirm",
            "ui.confirm",
            ActionContext::navigation(),
        ),
        (
            "navigate",
            "Navigate",
            "ui.tab_next",
            ActionContext::navigation(),
        ),
        (
            "advance",
            "Advance dialogue",
            "advance",
            ActionContext::gameplay(),
        ),
    ] {
        let query = BindingQuery::new(seat.0, &context, action);
        let mut prompt = resolver.resolve(query, Some(family));
        if let Some(space) = prompt
            .alternatives
            .iter()
            .find(|a| a.parts == [PromptPart::Key(KeyCode::Space)])
        {
            prompt.parts.clone_from(&space.parts);
        }
        let part = prompt.parts[0];
        let caption = match part {
            PromptPart::Key(KeyCode::KeyF) => "F".to_owned(),
            PromptPart::GamepadButton {
                button: GamepadButton::RightShoulder,
                ..
            } => match family {
                PromptFamily::PlayStation => "L1/R1",
                PromptFamily::Nintendo => "L/R",
                _ => "LB/RB",
            }
            .to_owned(),
            _ => catalog
                .assemble(&prompt, "", "")
                .ok_or("missing prompt")?
                .accessible_text()
                .to_owned(),
        };
        catalog.register(
            part,
            RichInlineBinding::new(
                [18. + caption.len() as f32 * 9., 24.],
                caption.clone(),
                RichTokenVisual::Keycap {
                    caption: caption.into(),
                    fill: Ink::from_srgb8(53, 78, 104, 255),
                    ink: Ink::WHITE,
                },
            )
            .ok_or("invalid keycap")?,
        );
        let target = node(&doc, key)?;
        doc.set_prompt(
            target,
            catalog
                .assemble(&prompt, "", &format!("  {label}"))
                .ok_or("unbound prompt")?,
        )?;
    }
    panel.family = Some(family);
    Ok(())
}
