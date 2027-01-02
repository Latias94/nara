use crate::{DialogueRichContent, UiDocument};
use fret_core::{
    NodeId, NodeKind,
    text::{HoldAction, RichTokenVisual},
};

#[derive(Debug, thiserror::Error)]
pub enum UiTextError {
    #[error("missing or stale text target")]
    InvalidTarget,
}
impl UiDocument {
    /// Apply the freshly resolved content after a binding, convention, family or locale change.
    pub fn set_prompt(
        &mut self,
        node: NodeId,
        content: DialogueRichContent,
    ) -> Result<(), UiTextError> {
        let tree = self.focus_tree();
        if !matches!(
            tree.kind(node),
            Some(NodeKind::Text(_) | NodeKind::RichText(_))
        ) {
            return Err(UiTextError::InvalidTarget);
        }
        let mut sem = tree.authored_semantics(node).cloned().unwrap_or_default();
        sem.label = Some(content.semantic.as_str().into());
        tree.set_rich_inline_text(node, content.rich, content.semantic, content.paints)
            .map_err(|_| UiTextError::InvalidTarget)?;
        tree.node_mut(node)
            .and_then(|mut n| n.set_semantics(Some(sem)))
            .map_err(|_| UiTextError::InvalidTarget)
    }
    pub fn set_prompt_hold(
        &mut self,
        node: NodeId,
        slot: u64,
        progress: Option<HoldAction>,
    ) -> bool {
        let Some(mut visual) = self
            .tree()
            .text_style(node)
            .and_then(|s| s.inline_token_paints.as_ref())
            .and_then(|p| p.iter().find(|p| p.slot() == slot))
            .map(|p| p.visual().clone())
        else {
            return false;
        };
        let RichTokenVisual::Sprite { hold, .. } = &mut visual else {
            return false;
        };
        let progress = progress.map(|p| {
            let clamped = if p.progress().is_finite() {
                p.progress().clamp(0., 1.)
            } else {
                0.
            };
            p.with_progress(clamped)
        });
        *hold = progress;
        self.focus_tree().set_rich_token_visual(node, slot, visual)
    }
}
