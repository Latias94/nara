use crate::DialogueRichContent;
use fret_core::text::{RichInlineBinding, RichInlineCatalog, RichInlinePart, RichTokenVisual};
use fret_render::Color;
use nara_input::{BindingQuery, PromptFamily, PromptPart, PromptResolver, ResolvedPrompt};

/// Overrides pair localized accessible names with cooked sprites, icons or keycaps.
#[derive(Default, Debug, Clone)]
pub struct PromptCatalog {
    entries: Vec<(PromptPart, RichInlineBinding)>,
}
impl PromptCatalog {
    pub fn register(&mut self, part: PromptPart, binding: RichInlineBinding) {
        self.entries.retain(|(p, _)| *p != part);
        self.entries.push((part, binding));
    }
    pub fn binding(&self, part: PromptPart) -> Option<RichInlineBinding> {
        if let Some((_, binding)) = self.entries.iter().find(|(p, _)| *p == part) {
            return Some(binding.clone());
        }
        use PromptPart::*;
        let label = match part {
            GamepadButton { family, button } => {
                family.button_label(button).unwrap_or("?").to_owned()
            }
            GamepadAxis { axis, .. } => format!("{axis:?}"),
            Key(k) => format!("{k:?}"),
            Mouse(b) => format!("Mouse {b:?}"),
            MouseMotion(a) => format!("Mouse {a:?}"),
            Wheel(a) => format!("Wheel {a:?}"),
            TouchControl(_) => "Touch".into(),
            Separator => "+".into(),
            Unbound => "Unbound".into(),
        };
        let width = 12.0 + label.chars().count() as f32 * 10.0;
        RichInlineBinding::new(
            [width, 24.],
            label.clone(),
            RichTokenVisual::Keycap {
                caption: label.into(),
                fill: Color::BLACK,
                ink: Color::WHITE,
            },
        )
    }
    pub fn resolve(
        &self,
        resolver: &PromptResolver<'_>,
        query: BindingQuery<'_>,
        family: Option<PromptFamily>,
        prefix: &str,
        suffix: &str,
    ) -> Option<DialogueRichContent> {
        self.assemble(&resolver.resolve(query, family), prefix, suffix)
    }
    pub fn assemble(
        &self,
        prompt: &ResolvedPrompt,
        prefix: &str,
        suffix: &str,
    ) -> Option<DialogueRichContent> {
        let mut catalog = RichInlineCatalog::default();
        let mut names = Vec::new();
        let parts = if prompt.parts.is_empty() {
            &[PromptPart::Unbound][..]
        } else {
            &prompt.parts
        };
        for &part in parts {
            let name = names.len().to_string();
            catalog.register(name.clone(), self.binding(part)?);
            names.push(name);
        }
        let parts = std::iter::once(RichInlinePart::Text(prefix))
            .chain(names.iter().map(|s| RichInlinePart::Inline(s)))
            .chain([RichInlinePart::Text(suffix)]);
        DialogueRichContent::assemble(&catalog, parts)
    }
}
