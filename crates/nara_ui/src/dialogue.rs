//! Game-owned presentation data. No simulation or narrative state is advanced here.
use crate::{UiDocument, UiTextError};
use fret_core::{
    NodeId, NodeKind, OccupantId,
    semantics::SemanticsNode,
    text::{
        RichInlineCatalog, RichInlinePart, RichText, RichToken, RichTokenPaint, TextEffect,
        TextStyle, VisibleCharsMode, next_reveal_grapheme, reveal_grapheme_count,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DialoguePresentationId(pub u64);
#[derive(Clone, Debug)]
pub struct DialoguePresentation {
    pub identity: DialoguePresentationId,
    pub speaker: Option<String>,
    pub body: DialogueRichContent,
    pub choices: Vec<DialogueChoiceView>,
    pub reveal: DialogueReveal,
    pub motion: DialogueMotion,
}
#[derive(Clone, Debug)]
pub struct DialogueChoiceView {
    pub choice_id: u64,
    pub label: DialogueRichContent,
    pub enabled: bool,
}
#[derive(Clone, Debug)]
pub struct DialogueRichContent {
    pub(crate) rich: RichText,
    pub(crate) semantic: String,
    pub(crate) paints: Vec<RichTokenPaint>,
}
impl DialogueRichContent {
    pub fn plain(text: &str) -> Self {
        Self::assemble(&RichInlineCatalog::default(), [RichInlinePart::Text(text)])
            .expect("literal text needs no inline bindings")
    }
    pub fn assemble<'a>(
        catalog: &RichInlineCatalog,
        parts: impl IntoIterator<Item = RichInlinePart<'a>>,
    ) -> Option<Self> {
        let (rich, semantic, paints) = catalog.assemble(parts)?;
        Some(Self {
            rich,
            semantic,
            paints,
        })
    }
    pub fn accessible_text(&self) -> &str {
        &self.semantic
    }
    /// Logical steps map to Fret grapheme counts, including both slot joiners.
    fn boundaries(&self) -> Vec<u32> {
        let mut text = self.rich.text.as_str();
        let slot = format!(
            "{}{}{}",
            RichToken::JOINER,
            RichToken::PLACEHOLDER,
            RichToken::JOINER
        );
        let mut ends = vec![0];
        let mut count = 0;
        while !text.is_empty() {
            if let Some(rest) = text.strip_prefix(&slot) {
                count += reveal_grapheme_count(&slot) as u32;
                text = rest;
            } else if let Some(cluster) = next_reveal_grapheme(text) {
                count += 1;
                text = &text[cluster.len()..];
            }
            ends.push(count);
        }
        ends
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DialogueReveal {
    #[default]
    All,
    Steps(usize),
}
#[derive(Clone, Copy, Debug, Default)]
pub enum DialogueMotion {
    #[default]
    None,
    Wave {
        amplitude: f32,
        frequency: f32,
        speed: f32,
    },
    Shake {
        amplitude: f32,
        frequency: f32,
        speed: f32,
    },
}
impl DialogueMotion {
    fn effect(self) -> Option<TextEffect> {
        let (amplitude, frequency, speed) = match self {
            Self::None => return None,
            Self::Wave {
                amplitude,
                frequency,
                speed,
            }
            | Self::Shake {
                amplitude,
                frequency,
                speed,
            } => (amplitude, frequency, speed),
        };
        let limit = |v: f32, max: f32| if v.is_finite() { v.clamp(0., max) } else { 0. };
        let (amplitude, frequency, speed) = (
            limit(amplitude, 16.),
            limit(frequency, 2.),
            limit(speed, 12.),
        );
        Some(if matches!(self, Self::Wave { .. }) {
            TextEffect::Wave {
                amplitude,
                frequency,
                speed,
            }
        } else {
            TextEffect::Shake {
                amplitude,
                frequency,
                speed,
            }
        })
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogueIntent {
    RevealAll,
    Advance,
    SelectChoice { choice_id: u64 },
    RequestSkip,
}

/// Retain one binding for the lifetime of the line. Call finish before reusing the node.
pub struct DialogueBinding {
    node: NodeId,
    occupant: OccupantId,
    original: Option<TextStyle>,
    kind: NodeKind,
    semantics: Option<SemanticsNode>,
    ends: Vec<u32>,
    step: usize,
    motion: DialogueMotion,
    last_press: Option<u64>,
}
impl UiDocument {
    pub fn set_reduced_motion(&mut self, reduced: bool) {
        self.focus_tree().set_reduced_motion(reduced);
    }
    pub fn begin_dialogue(
        &mut self,
        node: NodeId,
        line: &DialoguePresentation,
    ) -> Result<DialogueBinding, UiTextError> {
        let tree = self.tree();
        let mut binding = DialogueBinding {
            node,
            occupant: tree.occupant_id(node).ok_or(UiTextError::InvalidTarget)?,
            original: tree.text_style(node).cloned(),
            kind: tree.kind(node).cloned().ok_or(UiTextError::InvalidTarget)?,
            semantics: tree.authored_semantics(node).cloned(),
            ends: line.body.boundaries(),
            step: 0,
            motion: line.motion,
            last_press: None,
        };
        self.set_prompt(node, line.body.clone())?;
        binding.update(self, line.reveal)?;
        Ok(binding)
    }
}
impl DialogueBinding {
    pub fn steps(&self) -> usize {
        self.ends.len() - 1
    }
    pub fn visible_steps(&self) -> usize {
        self.step
    }
    fn check(&self, doc: &UiDocument) -> Result<(), UiTextError> {
        self.occupant
            .is_live_in(doc.tree())
            .then_some(())
            .ok_or(UiTextError::InvalidTarget)
    }
    /// Update progress or refresh the motion preference without replacing the shaped text.
    pub fn update(
        &mut self,
        doc: &mut UiDocument,
        reveal: DialogueReveal,
    ) -> Result<(), UiTextError> {
        self.check(doc)?;
        self.step = match reveal {
            DialogueReveal::All => self.steps(),
            DialogueReveal::Steps(n) => n.min(self.steps()),
        };
        let count = self.ends[self.step];
        let total = self.ends[self.steps()];
        let mut style = doc
            .tree()
            .text_style(self.node)
            .cloned()
            .unwrap_or_default();
        style.visible_chars_mode = VisibleCharsMode::AfterShaping;
        style.visible_chars = Some(count);
        style.visible_ratio = Some(if total == 0 {
            1.
        } else {
            count as f32 / total as f32
        });
        style.text_effect = if doc.tree().reduced_motion() {
            None
        } else {
            self.motion.effect()
        };
        doc.focus_tree()
            .node_mut(self.node)
            .and_then(|mut n| n.set_text_style(Some(style)))
            .map_err(|_| UiTextError::InvalidTarget)
    }
    /// Use the monotonic ID of the physical down edge, including on repeats.
    pub fn confirm(
        &mut self,
        doc: &mut UiDocument,
        press: u64,
    ) -> Result<Option<DialogueIntent>, UiTextError> {
        self.check(doc)?;
        if self.last_press.is_some_and(|id| press <= id) {
            return Ok(None);
        }
        self.last_press = Some(press);
        if self.step < self.steps() {
            self.update(doc, DialogueReveal::All)?;
            Ok(Some(DialogueIntent::RevealAll))
        } else {
            Ok(Some(DialogueIntent::Advance))
        }
    }
    pub fn finish(self, doc: &mut UiDocument) -> Result<(), UiTextError> {
        self.check(doc)?;
        doc.focus_tree()
            .node_mut(self.node)
            .and_then(|mut n| {
                n.set_kind(self.kind)?;
                n.set_inline_text_alt(None)?;
                n.set_semantics(self.semantics)?;
                n.set_text_style(self.original)
            })
            .map_err(|_| UiTextError::InvalidTarget)
    }
}
