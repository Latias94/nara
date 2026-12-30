use crate::DialogueRichContent;
use fret_core::text::{RichInlineBinding, RichInlineCatalog, RichInlinePart, RichTokenVisual};
use fret_render::Color;
use nara_input::{BindingQuery, PromptFamily, PromptPart, PromptResolver, ResolvedPrompt};

/// Overrides pair localized accessible names with cooked sprites, icons or keycaps.
#[derive(Debug, Clone)]
pub struct PromptCatalog {
    entries: Vec<(PromptPart, RichInlineBinding)>,
    keycap_height: f32,
}
impl Default for PromptCatalog {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            keycap_height: 24.0,
        }
    }
}
impl PromptCatalog {
    #[must_use]
    pub fn with_keycap_height(mut self, height: f32) -> Self {
        self.set_keycap_height(height);
        self
    }
    pub fn set_keycap_height(&mut self, height: f32) {
        if height.is_finite() && height > 0.0 {
            self.keycap_height = height.clamp(1.0, 1024.0);
        }
    }
    #[must_use]
    pub fn with_font_size(self, font_size: f32) -> Self {
        if !font_size.is_finite() || font_size <= 0.0 {
            return self;
        }
        self.with_keycap_height((font_size * 1.35).round().clamp(12.0, 64.0))
    }
    pub fn keycap_height(&self) -> f32 {
        self.keycap_height
    }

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
        let height = self.keycap_height;
        let pad = height * 0.5;
        let char_w = height * (10.0 / 24.0);
        let width = pad + label.chars().count() as f32 * char_w;
        if !width.is_finite() || width <= 0.0 {
            return None;
        }
        RichInlineBinding::new(
            [width, height],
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
