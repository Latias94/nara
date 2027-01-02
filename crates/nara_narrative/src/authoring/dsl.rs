//! Markdown dialogue authoring. Compile before import and publish the accompanying text
//! table through the game's localization workflow. Only the graph enters NDLG v1.

mod syntax;

use super::{DialogueDocument, SOURCE_VERSION};
use crate::{
    ContentDigest, DialogueChoiceOption, DialogueGraphAsset, DialogueNode,
    DialogueNodeKind as Kind, DialogueValidationError, MAX_DIALOGUE_NODES, MAX_ID_BYTES,
    MAX_NARRATIVE_SOURCE_BYTES, MAX_NODE_CHOICES, NarrativeValidationError,
    limits::{validate_identifier, validate_text},
};
use std::collections::BTreeMap;
use syntax::Cursor;
use thiserror::Error;

type Result<T> = std::result::Result<T, DialogueDslError>;

/// Source position counts lines and Unicode scalar values from one, including indentation.
#[derive(Debug, Error)]
#[error("{line}:{column}: {kind}")]
pub struct DialogueDslError {
    pub line: usize,
    pub column: usize,
    #[source]
    pub kind: DialogueDslErrorKind,
}

/// Errors in script syntax, canonical validation, or RON emission.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum DialogueDslErrorKind {
    #[error("{0}")]
    Syntax(&'static str),
    #[error("expected '{0}'")]
    Expected(&'static str),
    #[error("unknown node '{0}'")]
    UnknownNode(String),
    #[error("duplicate node '{0}'")]
    DuplicateNode(String),
    #[error("{0} exceeds {MAX_NARRATIVE_SOURCE_BYTES} bytes")]
    SourceTooLarge(&'static str),
    #[error(transparent)]
    Validation(#[from] NarrativeValidationError),
    #[error(transparent)]
    Graph(#[from] DialogueValidationError),
    #[error(transparent)]
    Ron(#[from] ron::Error),
}

impl From<&'static str> for DialogueDslErrorKind {
    fn from(message: &'static str) -> Self {
        Self::Syntax(message)
    }
}

/// Optional presentation hints attached to a line node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DialoguePresentation {
    pub portrait: Option<String>,
    pub emotion: Option<String>,
}

/// Canonical graph and authoring data. The graph digest covers exactly the NDLG bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledDialogueScript {
    pub asset: DialogueGraphAsset,
    /// Original dialogue and option text indexed by the corresponding `text_key`.
    pub texts: BTreeMap<String, String>,
    /// Presentation hints indexed by line node ID.
    pub presentation: BTreeMap<String, DialoguePresentation>,
    /// Other frontmatter fields (excluding `id` and `entry`).
    pub metadata: BTreeMap<String, String>,
}

/// Yield borrowed IDs from `[[term]]` and `[[id|display]]` in reading order, including repeats.
/// Ignore incomplete, empty and invalid references. Text remains untouched.
pub fn glossary_terms(text: &str) -> impl Iterator<Item = &str> {
    // Overlapping windows prefer the innermost opener, including in `[[[term]]]`.
    let mut start = None;
    text.as_bytes()
        .windows(2)
        .enumerate()
        .filter_map(move |(index, pair)| match pair {
            b"[[" => {
                start = Some(index + 2);
                None
            }
            b"]]" => {
                let body = &text[start.take()?..index];
                if body.contains(['[', ']']) {
                    return None;
                }
                let id = match body.split_once('|') {
                    Some((_, label)) if label.trim().is_empty() => return None,
                    Some((id, _)) => id.trim(),
                    None => body.trim(),
                };
                validate_identifier(id, "glossary term").ok().map(|()| id)
            }
            _ => None,
        })
}

/// Compile a `.dialogue.md` script. The first header defaults to both graph ID and entry.
/// Optional frontmatter between two standalone `---` lines accepts `id: name`, `entry: node`
/// and flat metadata. Blank lines and standalone `//` or HTML comments are ignored.
/// Use a bare continuation or prefix it with `|` to keep a colon or directive as text.
/// Each header starts an independent block, ending implicitly at END. Guards fall through
/// to the next statement on failure. Consecutive choices form a single yielding node.
///
/// `[emotion]`, `@portrait(id)` and `@key(id)` may follow the speaker. Untagged lines and
/// options receive stable keys derived from the graph, block and statement ordinal.
/// Strings use double quotes. Bare command arguments are text and positional arguments
/// use `arg0`, `arg1`, etc. Named arguments use `name=value`.
///
/// ```text
/// ## gate
/// 张辽 [angry] @key(gate.call): 八百骑，随我来！
/// [if: loyalty >= 80 && !city_starving] -> ride
/// * [if: gold >= 500] [重金收买] -> ride
/// * [退兵] -> END
/// ## ride
/// ~ add morale 10
/// ~ emit start_ambush(north_gate)
/// -> END
/// ```
pub fn compile_dialogue_markdown(source: &str) -> Result<CompiledDialogueScript> {
    if source.len() > MAX_NARRATIVE_SOURCE_BYTES {
        let prefix = &source[..source.floor_char_boundary(MAX_NARRATIVE_SOURCE_BYTES)];
        let mut at = Cursor::new(1, "");
        at.line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
        at.column = prefix
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .chars()
            .count()
            + 1;
        return Err(at.error(DialogueDslErrorKind::SourceTooLarge("Markdown")));
    }
    let source = source.strip_prefix('\u{FEFF}').unwrap_or(source);
    let mut compiler = Compiler::default();
    let mut first = true;
    let mut frontmatter = None;
    let mut comment = None;
    for (i, raw) in source.lines().enumerate() {
        let mut input = Cursor::new(i + 1, raw);
        if comment.is_none() && input.rest.starts_with("<!--") {
            comment = Some(input);
            input.take(4);
        }
        if comment.is_some() {
            if let Some(end) = input.rest.find("-->") {
                input.take(end + 3);
                input.end()?;
                comment = None;
            }
            continue;
        }
        if input.rest.is_empty() || input.rest.starts_with("//") {
            continue;
        }
        if input.rest.trim_end() == "---" && (first || frontmatter.is_some()) {
            frontmatter = first.then_some(input);
        } else if frontmatter.is_some() {
            compiler.field(input)?;
        } else if input.rest.starts_with("##") {
            compiler.header(input)?;
        } else {
            compiler.statement(input)?;
        }
        first = false;
    }
    if let Some(at) = comment {
        return Err(at.error("unterminated HTML comment"));
    }
    if let Some(at) = frontmatter {
        return Err(at.error("unterminated frontmatter"));
    }
    compiler.finish()
}

/// Emit canonical `.dialogue.ron` for the graph only. Keep the text table and presentation
/// hints from [`compile_dialogue_markdown`] separately when preparing localized content.
pub fn compile_dialogue_markdown_to_ron(source: &str) -> Result<String> {
    let graph = compile_dialogue_markdown(source)?.asset;
    let doc = DialogueDocument {
        version: SOURCE_VERSION,
        graph_id: graph.graph_id(),
        entry_node: graph.entry_node(),
        nodes: graph.nodes(),
    };
    let start = Cursor::new(1, "");
    let ron = ron::to_string(&doc).map_err(|err| start.error(err))?;
    if ron.len() > MAX_NARRATIVE_SOURCE_BYTES {
        return Err(start.error(DialogueDslErrorKind::SourceTooLarge("generated RON")));
    }
    Ok(ron)
}

#[derive(Default)]
struct Compiler<'a> {
    graph: Option<&'a str>,
    entry: Option<(&'a str, Cursor<'a>)>,
    metadata: BTreeMap<String, String>,
    block: Option<(&'a str, Cursor<'a>, usize)>,
    nodes: Vec<DialogueNode>,
    positions: BTreeMap<String, Cursor<'a>>,
    targets: Vec<(&'a str, Cursor<'a>)>,
    texts: BTreeMap<String, String>,
    presentation: BTreeMap<String, DialoguePresentation>,
}

// A statement can only fall through within its own header. Patch the preceding edge
// when its successor appears. Unpatched edges lead to a single shared terminal.
fn fallthrough(kind: &mut Kind) -> Option<&mut String> {
    match kind {
        Kind::Line { next, .. } | Kind::Mutate { next, .. } | Kind::Command { next, .. } => {
            Some(next)
        }
        Kind::Branch { else_node, .. } => Some(else_node),
        Kind::End | Kind::Jump { .. } | Kind::Choice { .. } => None,
    }
}

fn bounded_id(id: String) -> String {
    if id.len() <= MAX_ID_BYTES {
        id
    } else {
        format!("#{}", ContentDigest::blake3(id.as_bytes()))
    }
}

impl<'a> Compiler<'a> {
    fn field(&mut self, mut input: Cursor<'a>) -> Result<()> {
        let at = input;
        let key = input.id()?;
        input.expect(":")?;
        let value = input;
        let duplicate = match key {
            "id" => self.graph.replace(input.id()?).is_some(),
            "entry" => self.entry.replace((input.id()?, value)).is_some(),
            _ => {
                let text = input.take(input.rest.len());
                validate_text(text, "metadata").map_err(|err| value.error(err))?;
                self.metadata.insert(key.into(), text.into()).is_some()
            }
        };
        if duplicate {
            return Err(at.error("duplicate frontmatter field"));
        }
        input.end()
    }

    fn check_block(&self) -> Result<()> {
        if let Some((_, at, start)) = self.block
            && self.nodes.len() == start
        {
            return Err(at.error("empty dialogue block"));
        }
        Ok(())
    }

    fn header(&mut self, mut input: Cursor<'a>) -> Result<()> {
        self.check_block()?;
        input.expect("##")?;
        let at = input;
        let name = input.id()?;
        input.end()?;
        if name == "END" {
            return Err(at.error("END is reserved"));
        }
        if self.positions.contains_key(name) {
            return Err(at.error(DialogueDslErrorKind::DuplicateNode(name.into())));
        }
        self.graph.get_or_insert(name);
        self.entry.get_or_insert((name, at));
        self.block = Some((name, at, self.nodes.len()));
        Ok(())
    }

    fn target(&mut self, mut input: Cursor<'a>) -> Result<String> {
        let at = input;
        let target = input.id()?;
        input.end()?;
        self.targets.push((target, at));
        Ok(target.into())
    }

    fn push(&mut self, id: String, kind: Kind, at: Cursor<'a>) -> Result<()> {
        if self.nodes.len() == MAX_DIALOGUE_NODES {
            return Err(at.error(DialogueValidationError::TooManyNodes {
                actual: self.nodes.len() + 1,
            }));
        }
        self.positions.insert(id.clone(), at);
        self.nodes.push(DialogueNode { id, kind });
        Ok(())
    }

    fn statement(&mut self, mut input: Cursor<'a>) -> Result<()> {
        let at = input;
        let Some((block, _, start)) = self.block else {
            return Err(at.error("expected a ## node header"));
        };
        let ordinal = self.nodes.len() - start;
        if input.eat("*") {
            return self.choice(block, ordinal, at, input);
        }
        if input.rest.starts_with('|')
            || input.rest.starts_with("[[")
            || (!input.rest.starts_with(['~', '['])
                && !input.rest.starts_with("->")
                && !input.rest.contains([':', '：']))
        {
            return self.continuation(start, input);
        }
        let id = self.next_id(block, ordinal, at)?;
        let kind = if input.eat("~") {
            let verb_at = input;
            let verb = input.id()?;
            match verb {
                "emit" => Kind::Command {
                    command: input.command()?,
                    next: "END".into(),
                },
                "set" | "add" | "clear" => Kind::Mutate {
                    mutations: vec![input.mutation(verb)?],
                    next: "END".into(),
                },
                _ => return Err(verb_at.error("expected set, add, clear or emit")),
            }
        } else if input.rest.starts_with("[if") {
            let condition = input.guard()?;
            input.expect("->")?;
            Kind::Branch {
                condition,
                then_node: self.target(input)?,
                else_node: "END".into(),
            }
        } else if input.eat("->") {
            if input.rest.trim_end() == "END" {
                Kind::End
            } else {
                Kind::Jump {
                    target: self.target(input)?,
                }
            }
        } else {
            self.line(&id, input)?
        };
        self.push(id, kind, at)
    }

    fn next_id(&mut self, block: &str, ordinal: usize, at: Cursor<'a>) -> Result<String> {
        if ordinal == 0 {
            return Ok(block.into());
        }
        let id = bounded_id(format!("{block}#{ordinal}"));
        let edge = self
            .nodes
            .last_mut()
            .and_then(|node| fallthrough(&mut node.kind))
            .ok_or_else(|| at.error("expected a new header after jump or choices"))?;
        *edge = id.clone();
        Ok(id)
    }

    fn text_key(&self, id: &str) -> String {
        bounded_id(format!("{}.{id}", self.graph.unwrap_or_default()))
    }

    fn insert_text(&mut self, key: &str, text: &str, at: Cursor<'a>) -> Result<()> {
        if text.is_empty() {
            return Err(at.error("expected dialogue text"));
        }
        validate_text(text, "dialogue text").map_err(|err| at.error(err))?;
        if self.texts.insert(key.into(), text.into()).is_some() {
            return Err(at.error("duplicate localization key"));
        }
        Ok(())
    }

    fn line(&mut self, id: &str, mut input: Cursor<'a>) -> Result<Kind> {
        let at = input;
        let len = input
            .rest
            .find(['[', '@', ':', '：'])
            .ok_or_else(|| at.error("expected speaker"))?;
        let speaker = input.take(len);
        validate_identifier(speaker, "speaker").map_err(|err| at.error(err))?;
        let mut tags = DialoguePresentation::default();
        let mut key = None;
        while !input.eat(":") && !input.eat("：") {
            let tag = input;
            let duplicate = if input.eat("[") {
                let duplicate = tags.emotion.replace(input.id()?.into()).is_some();
                input.expect("]")?;
                duplicate
            } else {
                input.expect("@")?;
                let slot = match input.id()? {
                    "key" => &mut key,
                    "portrait" => &mut tags.portrait,
                    "emotion" => &mut tags.emotion,
                    _ => return Err(tag.error("unknown speaker tag")),
                };
                input.expect("(")?;
                let duplicate = slot.replace(input.id()?.into()).is_some();
                input.expect(")")?;
                duplicate
            };
            if duplicate {
                return Err(tag.error("duplicate speaker tag"));
            }
        }
        let text_key = key.unwrap_or_else(|| self.text_key(id));
        self.insert_text(&text_key, input.rest.trim_end(), input)?;
        if tags != DialoguePresentation::default() {
            self.presentation.insert(id.into(), tags);
        }
        Ok(Kind::Line {
            speaker_key: Some(speaker.into()),
            text_key,
            args: Vec::new(),
            plural_count: None,
            next: "END".into(),
        })
    }

    fn continuation(&mut self, start: usize, mut input: Cursor<'a>) -> Result<()> {
        let previous = self.nodes.get(start..).and_then(|nodes| nodes.last());
        let Some(Kind::Line { text_key, .. }) = previous.map(|node| &node.kind) else {
            return Err(input.error("expected a speaker followed by ':' or '：'"));
        };
        input.eat("|");
        let line = self
            .texts
            .get_mut(text_key)
            .ok_or_else(|| input.error("missing line text"))?;
        line.push('\n');
        line.push_str(input.rest.trim_end());
        validate_text(line, "dialogue text").map_err(|err| input.error(err))
    }

    fn choice(
        &mut self,
        block: &str,
        ordinal: usize,
        at: Cursor<'a>,
        mut input: Cursor<'a>,
    ) -> Result<()> {
        let condition = if input.rest.starts_with("[if:") {
            Some(input.guard()?)
        } else {
            None
        };
        input.expect("[")?;
        let label = input;
        let text = input.choice_label()?;
        if input.rest.starts_with('[') {
            return Err(input.error("unexpected second label, use [if: condition] before a choice"));
        }
        input.expect("->")?;
        let next = self.target(input)?;
        if ordinal == 0
            || !matches!(
                self.nodes.last().map(|node| &node.kind),
                Some(Kind::Choice { .. })
            )
        {
            let id = self.next_id(block, ordinal, at)?;
            self.push(
                id,
                Kind::Choice {
                    prompt_key: None,
                    prompt_args: Vec::new(),
                    prompt_plural_count: None,
                    options: Vec::new(),
                },
                at,
            )?;
        }
        let Some(DialogueNode {
            id,
            kind: Kind::Choice { options, .. },
        }) = self.nodes.last()
        else {
            return Err(at.error("expected choice node"));
        };
        if options.len() == MAX_NODE_CHOICES {
            return Err(at.error("too many choices"));
        }
        let choice_id = format!("choice{}", options.len() + 1);
        let text_key = self.text_key(&format!("{id}.{choice_id}"));
        self.insert_text(&text_key, text, label)?;
        if let Some(DialogueNode {
            kind: Kind::Choice { options, .. },
            ..
        }) = self.nodes.last_mut()
        {
            options.push(DialogueChoiceOption {
                choice_id,
                text_key,
                args: Vec::new(),
                plural_count: None,
                condition,
                next,
            });
        }
        Ok(())
    }

    fn finish(mut self) -> Result<CompiledDialogueScript> {
        self.check_block()?;
        let Some((entry, at)) = self.entry else {
            return Err(Cursor::new(1, "").error(DialogueValidationError::EmptyGraph));
        };
        if !self.positions.contains_key(entry) {
            return Err(at.error(DialogueDslErrorKind::UnknownNode(entry.into())));
        }
        let mut terminal = None;
        for &(target, location) in &self.targets {
            if target == "END" {
                terminal = Some(location);
            } else if !self.positions.contains_key(target) {
                return Err(location.error(DialogueDslErrorKind::UnknownNode(target.into())));
            }
        }
        for node in &mut self.nodes {
            if fallthrough(&mut node.kind).is_some_and(|edge| edge == "END") {
                terminal = self.positions.get(&node.id).copied();
                break;
            }
        }
        if let Some(location) = terminal {
            self.push("END".into(), Kind::End, location)?;
        }
        let asset = DialogueGraphAsset::new(self.graph.unwrap_or(entry), entry, self.nodes)
            .map_err(|err| {
                let location = match &err {
                    DialogueValidationError::UnboundedLogicCycle { node_id } => {
                        self.positions.get(node_id).copied().unwrap_or(at)
                    }
                    _ => at,
                };
                location.error(err)
            })?;
        Ok(CompiledDialogueScript {
            asset,
            texts: self.texts,
            presentation: self.presentation,
            metadata: self.metadata,
        })
    }
}

#[cfg(test)]
mod tests;
