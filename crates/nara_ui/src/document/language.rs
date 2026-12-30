use std::collections::HashMap;

use fret_core::{
    layout::Direction,
    text::{CjkLocale, TextLayoutCache},
};

use super::UiDocument;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiTextDirection {
    #[default]
    Auto,
    Ltr,
    Rtl,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid BCP 47 locale {0:?}")]
pub struct UiLocaleError(pub String);

/// Family names refer to fonts provided by the document or registered with the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiLanguageProfile {
    pub locale: String,
    pub fallback_locale: Option<String>,
    pub font_family: Option<String>,
    pub fallback_fonts: Vec<String>,
    /// Family preferences before Fret's built-in choices for each region.
    pub cjk_fallback_fonts: HashMap<CjkLocale, Vec<String>>,
    pub direction: UiTextDirection,
}

impl UiLanguageProfile {
    pub fn new(locale: impl Into<String>) -> Self {
        Self {
            locale: normalize(locale.into()),
            fallback_locale: None,
            font_family: None,
            fallback_fonts: Vec::new(),
            cjk_fallback_fonts: HashMap::new(),
            direction: UiTextDirection::Auto,
        }
    }

    #[must_use]
    pub fn fallback_locale(mut self, locale: impl Into<String>) -> Self {
        self.fallback_locale = Some(normalize(locale.into()));
        self
    }

    #[must_use]
    pub fn font_family(mut self, family: impl Into<String>) -> Self {
        self.font_family = Some(family.into());
        self
    }

    #[must_use]
    pub fn fallback_font(mut self, family: impl Into<String>) -> Self {
        self.fallback_fonts.push(family.into());
        self
    }

    #[must_use]
    pub fn cjk_fallback_fonts(
        mut self,
        locale: CjkLocale,
        families: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.cjk_fallback_fonts
            .insert(locale, families.into_iter().map(Into::into).collect());
        self
    }

    #[must_use]
    pub fn direction(mut self, direction: UiTextDirection) -> Self {
        self.direction = direction;
        self
    }

    /// Check both tags before installing the profile into a document.
    pub fn validate(&self) -> Result<(), UiLocaleError> {
        for tag in std::iter::once(&self.locale).chain(&self.fallback_locale) {
            if !valid_locale(tag) {
                return Err(UiLocaleError(tag.clone()));
            }
        }
        Ok(())
    }

    /// Search each language and its parents before trying the next preference.
    pub fn resolve_locale<'a>(&self, available: &[&'a str]) -> Option<&'a str> {
        for locale in std::iter::once(&self.locale).chain(&self.fallback_locale) {
            let mut candidate = locale.as_str();
            loop {
                if let Some(found) = available.iter().find(|tag| same_locale(tag, candidate)) {
                    return Some(*found);
                }
                let Some((parent, _)) = candidate.rsplit_once('-') else {
                    break;
                };
                candidate = parent;
                // Removing the last extension value also removes its singleton.
                if let Some((base, suffix)) = parent.rsplit_once('-')
                    && suffix.len() == 1
                    && !parent.contains("-x-")
                    && !parent.starts_with("x-")
                {
                    candidate = base;
                }
            }
        }
        None
    }

    pub fn resolved_direction(&self) -> UiTextDirection {
        if self.layout_direction().is_rtl() {
            UiTextDirection::Rtl
        } else {
            UiTextDirection::Ltr
        }
    }

    pub(super) fn layout_direction(&self) -> Direction {
        match self.direction {
            UiTextDirection::Auto => fret_data::i18n::document_direction(Some(&self.locale)),
            UiTextDirection::Ltr => Direction::Ltr,
            UiTextDirection::Rtl => Direction::Rtl,
        }
    }
}

fn normalize(tag: String) -> String {
    if tag.contains('_') {
        tag.replace('_', "-")
    } else {
        tag
    }
}

fn same_locale(tag: &str, candidate: &str) -> bool {
    tag.len() == candidate.len()
        && tag
            .bytes()
            .zip(candidate.bytes())
            .all(|(a, b)| a.eq_ignore_ascii_case(&b) || (a == b'_' && b == b'-'))
}

// Mirror the content locale syntax without introducing a content dependency.
fn valid_locale(tag: &str) -> bool {
    if tag.len() > 63
        || !tag.split('-').all(|part| {
            (1..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric())
        })
    {
        return false;
    }
    let alpha = |part: &str| part.bytes().all(|b| b.is_ascii_alphabetic());
    let lower = tag.to_ascii_lowercase();
    let mut parts = lower.split('-').peekable();
    let language = parts.next().unwrap_or_default();
    if language == "x" {
        return parts.next().is_some();
    }
    if language.len() < 2 || !alpha(language) {
        return false;
    }
    if language.len() <= 3 {
        for _ in 0..3 {
            if parts.next_if(|s| s.len() == 3 && alpha(s)).is_none() {
                break;
            }
        }
    }
    parts.next_if(|s| s.len() == 4 && alpha(s));
    parts.next_if(|s| {
        (s.len() == 2 && alpha(s)) || (s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
    });
    let mut seen = std::collections::BTreeSet::new();
    while let Some(variant) =
        parts.next_if(|s| s.len() >= 5 || (s.len() == 4 && s.as_bytes()[0].is_ascii_digit()))
    {
        if !seen.insert(variant) {
            return false;
        }
    }
    while let Some(singleton) = parts.next() {
        if singleton == "x" {
            return parts.next().is_some();
        }
        if singleton.len() != 1
            || !seen.insert(singleton)
            || parts.next_if(|s| s.len() >= 2).is_none()
        {
            return false;
        }
        while parts.next_if(|s| s.len() >= 2).is_some() {}
    }
    true
}

impl UiDocument {
    /// Sets Fret's system language and preferred sans-serif families. An installed
    /// Fret localizer continues to own the active translation locale and direction.
    pub fn set_language_profile(
        &mut self,
        mut profile: UiLanguageProfile,
    ) -> Result<(), UiLocaleError> {
        profile.locale = normalize(profile.locale);
        profile.fallback_locale = profile.fallback_locale.map(normalize);
        profile.validate()?;
        if self.inner.language.as_ref() == Some(&profile) {
            return Ok(());
        }
        let direction = profile.layout_direction();
        self.inner
            .data
            .set_system_locale(Some(&profile.locale), direction);
        if self.inner.data.localizer().is_none() {
            self.inner
                .tree
                .set_root_language(direction, Some(profile.locale.as_str().into()));
        }
        self.inner.language = Some(profile);
        self.apply_language_fonts();
        self.inner.tree.invalidate_text_measurements();
        Ok(())
    }

    pub fn language_profile(&self) -> Option<&UiLanguageProfile> {
        self.inner.language.as_ref()
    }

    pub(super) fn apply_language_fonts(&mut self) {
        let Some(profile) = &self.inner.language else {
            return;
        };
        apply_language_profile_to_cache(&mut self.inner.text, profile);
    }
}

pub(super) fn apply_language_profile_to_cache(
    text: &mut TextLayoutCache,
    profile: &UiLanguageProfile,
) {
    let general: Vec<_> = profile
        .font_family
        .iter()
        .chain(&profile.fallback_fonts)
        .map(String::as_str)
        .collect();
    text.set_default_fallback_families(&general);
    // An empty preference restores Fret's own defaults, including late registrations.
    for locale in [
        CjkLocale::ZhHans,
        CjkLocale::ZhHant,
        CjkLocale::Ja,
        CjkLocale::Ko,
    ] {
        let families: Vec<_> = profile
            .cjk_fallback_fonts
            .get(&locale)
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        text.set_fallback_families(locale, &families);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FontFace, Ui};

    #[test]
    fn locale_fallback_and_direction_are_independent() {
        for locale in ["ar-EG", "HE_il", "fa", "ur-PK"] {
            let profile = UiLanguageProfile::new(locale).fallback_locale("en-US");
            assert_eq!(profile.resolved_direction(), UiTextDirection::Rtl);
            assert_eq!(profile.resolve_locale(&["de", "en"]), Some("en"));
            assert_eq!(profile.resolve_locale(&["fr"]), None);
            assert_eq!(
                profile.direction(UiTextDirection::Ltr).resolved_direction(),
                UiTextDirection::Ltr
            );
        }
        let profile = UiLanguageProfile::new("fr_CA").fallback_locale("de");
        assert_eq!(profile.resolved_direction(), UiTextDirection::Ltr);
        assert_eq!(
            profile.resolve_locale(&["de", "fr", "fr-CA"]),
            Some("fr-CA")
        );
    }

    #[test]
    fn automatic_direction_follows_fret_scripts_and_languages() {
        for tag in ["pa-Arab-PK", "ps", "ug", "yi"] {
            assert_eq!(
                UiLanguageProfile::new(tag).resolved_direction(),
                UiTextDirection::Rtl
            );
        }
        assert_eq!(
            UiLanguageProfile::new("ar-Latn-EG").resolved_direction(),
            UiTextDirection::Ltr
        );
    }

    #[test]
    fn invalid_profile_never_reaches_fret() {
        let mut doc =
            UiDocument::from_fretb(include_bytes!("../../tests/fixtures/panel.fretb"), "Panel")
                .unwrap();
        let profile = UiLanguageProfile::new("en_US").fallback_locale("zh_Hant");
        doc.set_language_profile(profile.clone()).unwrap();
        assert_eq!(doc.tree().root_locale(), Some("en-US"));
        assert_eq!(profile.fallback_locale.as_deref(), Some("zh-Hant"));
        for bad in [
            "",
            " ",
            " en",
            "ar--EG",
            "en_",
            "abc!",
            "a",
            "42",
            "en-123456789",
            "en-u",
            "de-DE-DE",
            "en-a-ab-a-cd",
        ] {
            for invalid in [
                UiLanguageProfile::new(bad),
                profile.clone().fallback_locale(bad),
            ] {
                assert!(doc.set_language_profile(invalid).is_err());
                assert_eq!(doc.language_profile(), Some(&profile));
                assert_eq!(doc.tree().root_locale(), Some("en-US"));
            }
        }
    }

    #[test]
    fn script_parent_precedes_base_and_fallback() {
        let profile = UiLanguageProfile::new("zh_Hant_TW").fallback_locale("en_GB");
        assert_eq!(
            profile.resolve_locale(&["en", "zh", "ZH_hant"]),
            Some("ZH_hant")
        );
        assert_eq!(profile.resolve_locale(&["en-GB", "zh"]), Some("zh"));
        assert_eq!(profile.resolve_locale(&["en", "en-GB"]), Some("en-GB"));
    }

    #[test]
    fn detached_language_reverts_to_profile_after_localizer_removal() {
        struct Arabic;
        impl fret_data::i18n::Localizer for Arabic {
            fn revision(&self) -> u64 {
                1
            }
            fn locale(&self) -> &str {
                "ar"
            }
            fn direction(&self) -> Direction {
                Direction::Rtl
            }
            fn format(&self, _: &fret_data::i18n::L10nRequest<'_>, _: &mut String) -> bool {
                false
            }
        }
        let mut doc =
            UiDocument::from_fretb(include_bytes!("../../tests/fixtures/panel.fretb"), "Panel")
                .unwrap();
        doc.set_language_profile(UiLanguageProfile::new("en_US"))
            .unwrap();
        doc.data_mut().set_localizer(Some(Box::new(Arabic)));
        doc.inner
            .tree
            .set_root_language(Direction::Rtl, Some("ar".into()));
        assert_eq!(doc.detached().unwrap().tree().root_locale(), Some("ar"));
        doc.data_mut().set_localizer(None);
        let detached = doc.detached().unwrap();
        assert_eq!(detached.tree().root_locale(), Some("en-US"));
        assert!(!detached.tree().root_direction().is_rtl());
    }

    #[test]
    fn fallback_fonts_and_root_language_survive_snapshot() {
        let mut ui = Ui::default();
        let mono = FontFace::from_bytes(
            include_bytes!("../../assets/fret-ui-app/fonts/JetBrainsMonoVariable.ttf").to_vec(),
            0,
        )
        .unwrap();
        let profile = UiLanguageProfile::new("ar")
            .font_family("missing")
            .fallback_font(mono.family_name());
        let mut doc =
            UiDocument::from_fretb(include_bytes!("../../tests/fixtures/panel.fretb"), "Panel")
                .unwrap();
        doc.set_language_profile(profile.clone()).unwrap();
        ui.register_fallback_font(mono.clone());
        let id = ui.mount_overlay(doc);
        let mut doc = ui.unmount(id).unwrap();
        for document in [&mut doc.detached().unwrap(), &mut doc] {
            assert_eq!(document.language_profile(), Some(&profile));
            assert_eq!(document.tree().root_locale(), Some("ar"));
            assert!(document.tree().root_direction().is_rtl());
            assert_eq!(
                document
                    .inner
                    .text
                    .default_fallback_families()
                    .collect::<Vec<_>>(),
                [mono.family_name()]
            );
        }
    }
}
