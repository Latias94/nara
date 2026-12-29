//! One ferry, two ways to send it on. Keep the simulation independent of Fret's reveal clock.
use super::*;
use nara::{
    asset::AssetProductRef,
    audio::synth::*,
    narrative::ResolvedChoiceOption,
    ui::{
        DialogueBinding, DialogueChoiceView, DialoguePresentation, DialoguePresentationId,
        DialogueReveal, DialogueRichContent,
    },
};

const HUD: &[u8] = include_bytes!("hud.fretb");
const QUEST: &str = "ferry";
const ROUTES: [(&str, &str); 2] = [
    ("guard", "Take the watch road"),
    ("river", "Send it by water"),
];

fn graph() -> Demo<DialogueGraphAsset> {
    let choices = ROUTES.map(|(id, text)| DialogueChoiceOption {
        choice_id: id.into(),
        text_key: text.into(),
        args: vec![],
        plural_count: None,
        condition: None,
        next: id.into(),
    });
    let line = |id: &str, text: &str| DialogueNode {
        id: id.into(),
        kind: DialogueNodeKind::Line {
            speaker_key: Some("keeper".into()),
            text_key: text.into(),
            args: vec![],
            plural_count: None,
            next: "end".into(),
        },
    };
    Ok(DialogueGraphAsset::new(
        "crossing",
        "route",
        vec![
            DialogueNode {
                id: "route".into(),
                kind: DialogueNodeKind::Choice {
                    prompt_key: Some(
                        "Starlit passage  ·  星 夜 航 路     How shall we guide the last ferry?"
                            .into(),
                    ),
                    prompt_args: vec![],
                    prompt_plural_count: None,
                    options: choices.into(),
                },
            },
            line(
                "guard",
                "Carry the last light to the guard. He knows the old signal.",
            ),
            line(
                "river",
                "There it goes! See how the current carries the stars?",
            ),
            DialogueNode {
                id: "end".into(),
                kind: DialogueNodeKind::End,
            },
        ],
    )?)
}

fn catalog() -> Demo<QuestCatalogAsset> {
    let objective = QuestObjectiveDef {
        objective_id: "light".into(),
        description_key: "light".into(),
        target_count: 1,
        progress_key: None,
        args: vec![],
        plural_count: None,
    };
    let stage = QuestStageDef {
        stage_id: "crossing".into(),
        title_key: "crossing".into(),
        objectives: vec![objective],
        completion_condition: None,
        failure_condition: None,
        on_enter: vec![],
        on_complete: vec![],
    };
    Ok(QuestCatalogAsset::new(
        "valley",
        vec![QuestDef {
            quest_id: QUEST.into(),
            title_key: "Ferry".into(),
            description_key: "route".into(),
            prerequisites: vec![],
            auto_start: false,
            start_condition: None,
            stages: vec![stage],
            completion_condition: None,
            failure_condition: None,
            on_complete: vec![],
            on_fail: vec![],
            reward_commands: vec![],
        }],
    )?)
}

#[derive(Resource, Clone)]
pub struct Story {
    graph: DialogueGraphAsset,
    session: DialogueSession,
    board: NarrativeBlackboard,
    catalog: QuestCatalogAsset,
    tracker: QuestTracker,
    courier: bool,
    speaker: &'static str,
    body: String,
    choices: Vec<ResolvedChoiceOption>,
    revision: u64,
    reveal: f32,
}
impl Story {
    pub fn active(&self) -> bool {
        !self.body.is_empty()
    }
    pub fn state(&self) -> &QuestState {
        self.tracker.state(QUEST)
    }
    fn complete(&mut self) -> Demo {
        self.tracker
            .record_progress(&self.catalog, QUEST, "light", 1)?;
        self.tracker.evaluate(&self.catalog, &mut self.board)?;
        Ok(())
    }
    pub fn close(&mut self) {
        self.body.clear();
        self.choices.clear();
        self.revision += 1;
    }
    pub fn talk(&mut self, guard: bool, choice: Option<usize>) -> Demo {
        self.revision += 1;
        self.reveal = 0.;

        self.speaker = if guard {
            "Lantern Guard"
        } else {
            "Shrine Keeper"
        };
        if self.tracker.is_completed(QUEST) {
            self.body = "Safe passage, traveler. The ferry is home.".into();
        } else if guard {
            if self.courier {
                self.complete()?;
                self.body = "A light for the last boat! I'll raise it above the pass.".into();
            } else {
                self.body = "The keeper waits beyond the bridge, west of here.".into();
            }
        } else if self.courier {
            self.body = "The lantern guard is on the east bank.".into();
        } else {
            if self.state() == &QuestState::Inactive {
                self.tracker
                    .start_quest(&self.catalog, QUEST, &mut self.board)?;
            }
            if let Some(i) = choice {
                let picked = self.choices.get(i).ok_or("no such route")?;
                self.session.select_choice(&self.graph, &picked.choice_id)?;
                self.choices.clear();
            } else {
                self.session = DialogueSession::start(self.session.graph_ref(), &self.graph);
            }
            match self.session.step(&self.graph, &mut self.board)? {
                DialogueStepOutcome::Choices {
                    options,
                    prompt_key,
                    ..
                } => {
                    self.body = prompt_key.ok_or("missing route prompt")?;
                    self.choices = options;
                }
                DialogueStepOutcome::Line {
                    node_id, text_key, ..
                } => {
                    self.body = text_key;
                    self.courier = node_id == "guard";
                    if !self.courier {
                        self.complete()?;
                    }
                }
                _ => return Err("expected a route or its response".into()),
            }
        }
        Ok(())
    }
    fn choosing(&self) -> bool {
        !self.choices.is_empty()
    }
}

#[derive(Resource)]
pub(super) struct Sounds {
    chime: Handle<AudioClip>,
    blip: Handle<AudioClip>,
}
fn sounds(world: &mut World) -> Demo<Sounds> {
    const RATE: u32 = 24000;
    let mut rng = NoiseGen::new(118, NoiseKind::Pink);
    let mut low = OnePoleFilter::low_pass(RATE, 1900.);
    let mut high = OnePoleFilter::high_pass(RATE, 190.);
    let mut stream = (0..RATE * 8)
        .map(|_| high.process(low.process(rng.sample())))
        .collect::<Vec<_>>();
    normalize_peak_mono(&mut stream, 0.12);
    declick_mono(&mut stream, RATE, 0.015);
    let clip = add_asset(world, AudioClip::from_mono_f32(RATE, &stream)?)?;
    world.spawn(AudioPlayer::new(clip).with_looping(true));
    let mut tone = |freq: f32, decay: f32| -> Demo<Handle<AudioClip>> {
        let mut fundamental = Oscillator::new(RATE, Waveform::Sine);
        let mut partial = Oscillator::new(RATE, Waveform::Sine);
        let mut wave = (0..(RATE as f32 * 7. / decay) as u32)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                (0.11 * fundamental.sample_at(freq) + 0.032 * partial.sample_at(freq * 2.71))
                    * (-decay * t).exp()
            })
            .collect::<Vec<_>>();
        declick_mono(&mut wave, RATE, 0.004);
        Ok(add_asset(world, AudioClip::from_mono_f32(RATE, &wave)?)?)
    };
    Ok(Sounds {
        chime: tone(1175., 3.)?,
        blip: tone(690., 55.)?,
    })
}

pub(super) struct Panel {
    badge: UiId,
    target: RenderTarget,
    line: Option<(UiId, DialogueBinding)>,
    revision: u64,
    last: String,
}
pub fn mount(world: &mut World, target: RenderTarget) -> Demo {
    let graph = graph()?;
    let id = AssetProductRef::primary("01950000-0000-7000-8000-00000000118a".parse()?);
    world.insert_resource(Story {
        session: DialogueSession::start(id, &graph),
        graph,
        board: NarrativeBlackboard::new(),
        catalog: catalog()?,
        tracker: QuestTracker::new(),
        courier: false,
        speaker: "",
        body: String::new(),
        choices: Vec::new(),
        revision: 0,
        reveal: 0.,
    });
    let audio = sounds(world)?;
    world.insert_resource(audio);
    let mut badge = UiDocument::from_fretb(HUD, "Badge")?;
    // Settle authored text before applying retained prompts to the same nodes.
    badge.prepare_for_inspection(SIZE.width as f32, SIZE.height as f32, 1.)?;
    let badge = world
        .non_send_mut::<Ui>()
        .mount(badge, UiSurfaceMode::ScreenOverlay { target });
    world.insert_non_send(Panel {
        badge,
        target,
        line: None,
        revision: 0,
        last: String::new(),
    });
    Ok(())
}

fn text(doc: &mut UiDocument, key: &str, value: &str) -> Demo {
    let node = doc
        .tree()
        .find_by_key(doc.root(), key)
        .ok_or("missing text key")?;
    doc.set_prompt(node, DialogueRichContent::plain(value))?;
    Ok(())
}
impl Panel {
    fn sync(&mut self, ui: &mut Ui, s: &Story, j: &Journey, near: bool) -> Demo {
        let time = match j.shot {
            Shot::Dusk => "Dusk",
            Shot::Noon => "Noon",
            Shot::Gate => "Cutaway",
        };
        let on = |v| if v { "on" } else { "off" };
        let mode = format!(
            "{time}   /   DoF {}   /   Silhouette {}",
            on(j.tilt),
            on(j.outline)
        );
        let quest = if near && !s.active() {
            "[E]   Talk"
        } else if s.tracker.is_completed(QUEST) {
            "Complete   ·   The last ferry"
        } else if s.courier {
            "Quest   ·   Bring light to the guard"
        } else if s.state() == &QuestState::Inactive {
            "Quest   ·   Find the keeper to the west"
        } else {
            "Quest   ·   Choose a route"
        };
        let stamp = format!("{mode}{quest}");
        if stamp != self.last {
            let mut doc = ui.document_mut(self.badge).ok_or("badge")?;
            text(&mut doc, "mode", &mode)?;
            text(&mut doc, "quest", quest)?;
            self.last = stamp;
        }
        if self.revision != s.revision {
            if let Some((id, binding)) = self.line.take() {
                binding.finish(&mut ui.unmount(id).ok_or("conversation")?)?;
            }
            if s.active() {
                let mut doc = UiDocument::from_fretb(HUD, "Conversation")?;
                doc.register_font_face(&FontFace::from_bytes(
                    include!("../../tests/integration/builtin_schema_round_trip_font.rs").to_vec(),
                    0,
                )?);
                doc.prepare_for_inspection(SIZE.width as f32, SIZE.height as f32, 1.)?;
                text(&mut doc, "speaker", s.speaker)?;
                let choices: Vec<_> = s
                    .choices
                    .iter()
                    .enumerate()
                    .map(|(i, opt)| DialogueChoiceView {
                        choice_id: (i + 1) as u64,
                        label: DialogueRichContent::plain(&opt.text_key),
                        enabled: true,
                    })
                    .collect();
                let actions = if choices.is_empty() {
                    "[E]   Continue".into()
                } else {
                    choices
                        .iter()
                        .map(|c| format!("[{}]   {}", c.choice_id, c.label.accessible_text()))
                        .collect::<Vec<_>>()
                        .join("          ")
                };
                text(&mut doc, "actions", &actions)?;
                let node = doc.tree().find_by_key(doc.root(), "body").ok_or("body")?;
                let binding = doc.begin_dialogue(
                    node,
                    &DialoguePresentation {
                        identity: DialoguePresentationId(s.revision),
                        speaker: Some(s.speaker.into()),
                        body: DialogueRichContent::plain(&s.body),
                        choices,
                        reveal: DialogueReveal::Steps(0),
                        motion: Default::default(),
                    },
                )?;
                let mode = UiSurfaceMode::ScreenOverlay {
                    target: self.target,
                };
                self.line = Some((ui.mount(doc, mode), binding));
            }
            self.revision = s.revision;
        }
        if let Some((id, binding)) = &mut self.line {
            let n = (s.reveal as usize).min(binding.steps());
            if binding.visible_steps() != n {
                let mut doc = ui.document_mut(*id).ok_or("line")?;
                binding.update(&mut doc, DialogueReveal::Steps(n))?;
            }
        }
        Ok(())
    }
}

pub(super) fn update(
    (keys, time, j, audio): (
        Res<ButtonInput<KeyCode>>,
        Res<RealTime>,
        Res<Journey>,
        Res<Sounds>,
    ),
    mut s: ResMut<Story>,
    mut panel: NonSendMut<Panel>,
    mut ui: NonSendMut<Ui>,
    mut cmd: Commands,
) {
    use KeyCode::*;
    let guard = j.pos.distance(actors::GUARD) < 2.1;
    let near = guard || j.pos.distance(actors::KEEPER) < 2.1;
    let choice = [Digit1, Digit2].iter().position(|&k| keys.just_pressed(k));
    let confirm = keys.just_pressed(KeyE) || keys.just_pressed(Enter);
    let typing = (s.reveal as usize) < s.body.chars().count();
    if choice.is_some() && s.choosing() || confirm && near && !s.active() {
        let selected = choice.filter(|_| s.choosing());
        s.talk(guard, selected).expect("valid story step");
        cmd.spawn(AudioPlayer::one_shot(audio.chime).with_clock_mode(AudioClockMode::Realtime));
    } else if confirm && s.active() {
        if typing {
            s.reveal = s.body.chars().count() as f32;
        } else if !s.choosing() {
            s.close();
        }
    } else if typing {
        let old = s.reveal as usize;
        s.reveal += time.delta_seconds() * 35.;
        if old / 4 != s.reveal as usize / 4 {
            cmd.spawn(AudioPlayer::one_shot(audio.blip).with_clock_mode(AudioClockMode::Realtime));
        }
    }
    panel.sync(&mut ui, &s, &j, near).expect("mounted dialogue");
}
