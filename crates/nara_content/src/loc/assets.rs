use super::{LocaleId, locale::parent_tag};
use std::collections::BTreeMap;

/// Detects right-to-left languages by primary subtag, accepting platform locale separators.
#[must_use]
pub fn is_rtl_locale(locale: &str) -> bool {
    let language = locale.split(['-', '_']).next().unwrap_or_default();
    ["ar", "he", "iw", "fa", "ur", "ps", "sd", "ug", "yi", "dv"]
        .iter()
        .any(|tag| language.eq_ignore_ascii_case(tag))
}

/// Localized choices for one asset, with a required default for unmatched languages.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    any(feature = "authoring", feature = "cooked"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(feature = "authoring", serde(deny_unknown_fields))]
pub struct LocaleAssetMap<T> {
    pub default: T,
    #[cfg_attr(
        feature = "authoring",
        serde(deserialize_with = "super::unique_ron_map")
    )]
    pub overrides: BTreeMap<LocaleId, T>,
}

impl<T> LocaleAssetMap<T> {
    pub fn new(default: T) -> Self {
        Self {
            default,
            overrides: BTreeMap::new(),
        }
    }

    pub fn insert(&mut self, locale: LocaleId, asset: T) -> Option<T> {
        self.overrides.insert(locale, asset)
    }

    /// Tries the exact locale and each BCP-47 parent before the default.
    pub fn resolve(&self, locale: &LocaleId) -> &T {
        std::iter::successors(Some(locale.as_str()), |tag| parent_tag(tag))
            .find_map(|tag| self.overrides.get(tag))
            .unwrap_or(&self.default)
    }
}

/// Font paths keyed by locale.
pub type LocaleFontMap = LocaleAssetMap<String>;
/// Alternative paths for one localized asset.
pub type LocaleAssetOverrides = LocaleAssetMap<String>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_script_language_and_default_precedence() {
        let mut fonts = LocaleFontMap::new("default".into());
        let locale = LocaleId::parse("ZH-hans-cn").unwrap();
        assert_eq!(fonts.resolve(&locale), "default");
        for tag in ["zh", "zh-Hans", "zh-Hans-CN"] {
            fonts.insert(LocaleId::parse(tag).unwrap(), tag.into());
            assert_eq!(fonts.resolve(&locale), tag);
        }
        assert_eq!(
            fonts.resolve(&LocaleId::parse("zh-Hans-CN-u-ca-chinese").unwrap()),
            "zh-Hans-CN"
        );
        assert_eq!(fonts.resolve(&LocaleId::parse("zh-Hant").unwrap()), "zh");
    }

    #[test]
    fn rtl_matches_only_primary_subtags() {
        for tag in [
            "ar-EG", "he_IL", "Iw", "fa-IR", "Ur_PK", "PS", "sd", "ug", "yi", "dv",
        ] {
            assert!(is_rtl_locale(tag), "{tag}");
        }
        for tag in ["en-US", "zh-Hans", "en-AR", "ara", ""] {
            assert!(!is_rtl_locale(tag), "{tag}");
        }
    }

    #[cfg(feature = "authoring")]
    #[test]
    fn authored_maps_validate_and_canonicalize_keys() {
        let map: LocaleAssetOverrides =
            ron::from_str(r#"(default:"a",overrides:{"en-us":"b"})"#).unwrap();
        assert_eq!(map.resolve(&LocaleId::parse("en-US").unwrap()), "b");
        assert_eq!(
            ron::from_str::<LocaleAssetOverrides>(&ron::to_string(&map).unwrap()).unwrap(),
            map
        );
        assert!(
            ron::from_str::<LocaleAssetOverrides>(r#"(default:"a",overrides:{"en--us":"b"})"#)
                .is_err()
        );
        assert!(
            ron::from_str::<LocaleAssetOverrides>(r#"(default:"a",overrides:{"en":"a","EN":"b"})"#)
                .is_err()
        );
    }
}
