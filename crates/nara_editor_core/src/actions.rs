//! Context-scoped shortcuts independent of the native shell's focus implementation.

use std::collections::BTreeMap;

use crate::viewport::{TileBrushMode, ToolMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileBrushAction {
    Previous,
    Next,
    Mode(TileBrushMode),
}

impl TileBrushAction {
    pub fn from_command(id: u64) -> Option<Self> {
        Some(match id {
            106 => Self::Previous,
            107 => Self::Next,
            108 => Self::Mode(TileBrushMode::Paint),
            109 => Self::Mode(TileBrushMode::Erase),
            110 => Self::Mode(TileBrushMode::FloodFill),
            111 => Self::Mode(TileBrushMode::Autotile4Bit),
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ActionContext {
    Workspace,
    Viewport,
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Shortcut {
    pub key: &'static str,
    pub primary: bool,
    pub shift: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorAction {
    Save,
    Undo,
    Redo,
    Delete,
    Cancel,
    FrameSelection,
    Tool(ToolMode),
}

pub struct EditorKeymap(BTreeMap<(ActionContext, Shortcut), EditorAction>);

impl Default for EditorKeymap {
    fn default() -> Self {
        use ActionContext::{Viewport, Workspace};
        use EditorAction::*;
        let key = |key| Shortcut {
            key,
            primary: false,
            shift: false,
        };
        let primary = |key, shift| Shortcut {
            key,
            primary: true,
            shift,
        };
        Self(BTreeMap::from([
            ((Workspace, primary("s", false)), Save),
            ((Workspace, primary("z", false)), Undo),
            ((Workspace, primary("z", true)), Redo),
            ((Workspace, primary("y", false)), Redo),
            ((Viewport, key("escape")), Cancel),
            ((Viewport, key("delete")), Delete),
            ((Viewport, key("f")), FrameSelection),
            ((Viewport, key("q")), Tool(ToolMode::Select)),
            ((Viewport, key("w")), Tool(ToolMode::Move)),
            ((Viewport, key("e")), Tool(ToolMode::Rotate)),
            ((Viewport, key("r")), Tool(ToolMode::Scale)),
            ((Viewport, key("b")), Tool(ToolMode::TileBrush)),
        ]))
    }
}

impl EditorKeymap {
    pub fn bind(&mut self, context: ActionContext, shortcut: Shortcut, action: EditorAction) {
        self.0.insert((context, shortcut), action);
    }

    pub fn resolve(
        &self,
        context: ActionContext,
        key: &str,
        primary: bool,
        shift: bool,
    ) -> Option<EditorAction> {
        let accepts = |(scope, binding): &(ActionContext, Shortcut)| {
            *scope == context
                && binding.key == key
                && binding.primary == primary
                && binding.shift == shift
        };
        self.0
            .iter()
            .find(|(binding, _)| accepts(binding))
            .map(|(_, action)| *action)
            .or_else(|| {
                if context != ActionContext::Viewport {
                    return None;
                }
                self.0
                    .iter()
                    .find(|((scope, binding), _)| {
                        *scope == ActionContext::Workspace
                            && binding.key == key
                            && binding.primary == primary
                            && binding.shift == shift
                    })
                    .map(|(_, action)| *action)
            })
    }
}

/// Cached command indices in registry order. Registry revisions cover labels and ordering,
/// while enablement is evaluated separately by the host on every presentation.
#[derive(Default)]
pub struct CommandPaletteIndex {
    revision: Option<u64>,
    labels: Vec<String>,
    query: String,
    matches: Vec<usize>,
    searches: u64,
}

impl CommandPaletteIndex {
    pub fn search(
        &mut self,
        revision: u64,
        labels: impl FnOnce() -> Vec<String>,
        query: &str,
    ) -> &[usize] {
        let rebuild = self.revision != Some(revision);
        if rebuild {
            self.labels = labels()
                .into_iter()
                .map(|label| label.to_lowercase())
                .collect();
            self.revision = Some(revision);
        }
        if rebuild || self.query != query {
            query.clone_into(&mut self.query);
            let needle = query.trim().to_lowercase();
            self.matches.clear();
            self.matches.extend(
                self.labels
                    .iter()
                    .enumerate()
                    .filter_map(|(i, label)| label.contains(&needle).then_some(i)),
            );
            self.searches += 1;
        }
        &self.matches
    }
    pub fn search_count(&self) -> u64 {
        self.searches
    }
}

#[test]
fn palette_reuses_results_until_registry_or_query_changes() {
    let mut index = CommandPaletteIndex::default();
    assert_eq!(
        index.search(1, || vec!["Undo".into(), "Redo".into()], " UNDO "),
        &[0]
    );
    assert_eq!(index.search(1, || panic!(), " UNDO "), &[0]);
    assert_eq!(index.search_count(), 1);
    assert_eq!(index.search(1, || panic!(), "re"), &[1]);
    assert_eq!(index.search(2, || vec!["RELOAD".into()], "re"), &[0]);
    assert_eq!(index.search_count(), 3);
}
