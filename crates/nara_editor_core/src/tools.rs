#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ToolMode {
    #[default]
    Select,
    Move,
    Rotate,
    Scale,
    TileBrush,
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileBrushMode {
    #[default]
    Paint,
    Erase,
    FloodFill,
    Auto,
}

/// An accepted input can move a preview without publishing an undo entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolActionOutcome {
    Unchanged,
    PreviewChanged,
    Committed,
    Cancelled,
}

impl ToolActionOutcome {
    pub(crate) fn preview(changed: bool) -> Self {
        if changed {
            Self::PreviewChanged
        } else {
            Self::Unchanged
        }
    }

    pub(crate) fn finished(commit: bool, changed: bool) -> Self {
        match (commit, changed) {
            (false, _) => Self::Cancelled,
            (true, true) => Self::Committed,
            (true, false) => Self::Unchanged,
        }
    }
}

/// One active gesture. Construction acquires its target. The host owns pointer capture
/// and translates input into the tool's coordinates. Each call borrows the editing
/// context only for that event, so the host can render between samples.
///
/// Finish consumes the gesture. Cancel on rejected capture, Escape or focus loss.
pub trait EditorTool: Sized {
    type Context<'a>;
    type Input;
    type Preview<'a>
    where
        Self: 'a;
    type Error;

    fn preview(&self) -> Self::Preview<'_>;
    fn update_preview(
        &mut self,
        context: Self::Context<'_>,
        input: Self::Input,
    ) -> Result<ToolActionOutcome, Self::Error>;
    fn finish(
        self,
        context: Self::Context<'_>,
        commit: bool,
    ) -> Result<ToolActionOutcome, Self::Error>;
}
