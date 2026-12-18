use std::{
    borrow::Borrow,
    collections::{BTreeMap, BTreeSet},
    fmt,
    str::FromStr,
};

const MAX_LOCALE_BYTES: usize = 63;

/// A canonical, well-formed ASCII language tag, without a registry lookup for aliases.
///
/// Supports language, extlang, script, region, variant, extension and private-use subtags.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(
    any(feature = "authoring", feature = "cooked"),
    derive(serde::Serialize),
    serde(transparent)
)]
pub struct LocaleId(String);

#[cfg(any(feature = "authoring", feature = "cooked"))]
impl<'de> serde::Deserialize<'de> for LocaleId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("expected a well-formed ASCII language tag of at most {MAX_LOCALE_BYTES} bytes")]
pub struct LocaleIdError;

impl LocaleId {
    pub fn parse(tag: &str) -> Result<Self, LocaleIdError> {
        if tag.len() > MAX_LOCALE_BYTES
            || !tag.split('-').all(|part| {
                (1..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric())
            })
        {
            return Err(LocaleIdError);
        }

        let lowercase = tag.to_ascii_lowercase();
        let mut parts = lowercase.split('-').peekable();
        let language = parts.next().ok_or(LocaleIdError)?;
        if language == "x" {
            return if parts.next().is_some() {
                Ok(Self(lowercase))
            } else {
                Err(LocaleIdError)
            };
        }
        if language.len() < 2 || !alpha(language) {
            return Err(LocaleIdError);
        }

        let mut offset = language.len() + 1;
        if language.len() <= 3 {
            for _ in 0..3 {
                if parts
                    .next_if(|part| part.len() == 3 && alpha(part))
                    .is_none()
                {
                    break;
                }
                offset += 4;
            }
        }
        let script = parts
            .next_if(|part| part.len() == 4 && alpha(part))
            .map(|_| offset);
        if script.is_some() {
            offset += 5;
        }
        let region = parts
            .next_if(|part| {
                (part.len() == 2 && alpha(part))
                    || (part.len() == 3 && part.bytes().all(|b| b.is_ascii_digit()))
            })
            .map(|part| {
                let start = offset;
                offset += part.len() + 1;
                start..offset - 1
            });

        let mut variants = BTreeSet::new();
        while let Some(variant) = parts.next_if(|part| {
            part.len() >= 5 || (part.len() == 4 && part.as_bytes()[0].is_ascii_digit())
        }) {
            if !variants.insert(variant) {
                return Err(LocaleIdError);
            }
            offset += variant.len() + 1;
        }

        let base_end = offset - 1;
        let mut extensions = BTreeMap::new();
        let mut private_use = None;
        while let Some(singleton) = parts.next() {
            let start = offset;
            if singleton == "x" {
                if parts.next().is_none() {
                    return Err(LocaleIdError);
                }
                private_use = Some(&lowercase[start..]);
                break;
            }
            if singleton.len() != 1 {
                return Err(LocaleIdError);
            }
            offset += 2;
            let first = parts.next_if(|part| part.len() >= 2).ok_or(LocaleIdError)?;
            offset += first.len() + 1;
            while let Some(part) = parts.next_if(|part| part.len() >= 2) {
                offset += part.len() + 1;
            }
            if extensions
                .insert(singleton, &lowercase[start..offset - 1])
                .is_some()
            {
                return Err(LocaleIdError);
            }
        }

        let mut canonical = String::with_capacity(lowercase.len());
        canonical.push_str(&lowercase[..base_end]);
        for block in extensions.into_values().chain(private_use) {
            canonical.push('-');
            canonical.push_str(block);
        }
        if let Some(start) = script {
            canonical[start..start + 1].make_ascii_uppercase();
        }
        if let Some(region) = region {
            canonical[region].make_ascii_uppercase();
        }
        Ok(Self(canonical))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn language(&self) -> &str {
        self.as_str()
            .split_once('-')
            .map_or(self.as_str(), |(language, _)| language)
    }

    /// Truncates a subtag for lookup, dropping any singleton left at the end.
    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        parent_tag(self.as_str()).map(|tag| Self(tag.to_owned()))
    }
}

pub(super) fn parent_tag(tag: &str) -> Option<&str> {
    let (parent, _) = tag.rsplit_once('-')?;
    if parent.rsplit('-').next()?.len() == 1 && !parent.starts_with("x-") && !parent.contains("-x-")
    {
        return parent.rsplit_once('-').map(|(tag, _)| tag);
    }
    Some(parent)
}

fn alpha(part: &str) -> bool {
    part.bytes().all(|b| b.is_ascii_alphabetic())
}

impl FromStr for LocaleId {
    type Err = LocaleIdError;

    fn from_str(tag: &str) -> Result<Self, Self::Err> {
        Self::parse(tag)
    }
}

impl fmt::Display for LocaleId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Borrow<str> for LocaleId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl Default for LocaleId {
    fn default() -> Self {
        Self("en".to_owned())
    }
}

/// Cardinal plural categories with stable NLOC wire tags.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
#[repr(u8)]
pub enum PluralCategory {
    Zero = 0,
    One = 1,
    Two = 2,
    Few = 3,
    Many = 4,
    Other = 5,
}

impl PluralCategory {
    #[cfg(feature = "cooked")]
    pub(super) const CATEGORIES: [Self; 6] = [
        Self::Zero,
        Self::One,
        Self::Two,
        Self::Few,
        Self::Many,
        Self::Other,
    ];

    /// Selects a CLDR 48 cardinal form for an integer using the built-in language families.
    /// Negative counts follow the same selection as their absolute magnitude.
    #[must_use]
    pub fn select(locale: &LocaleId, count: i64) -> Self {
        use PluralCategory::{Few, Many, One, Other, Two, Zero};

        let n = count.unsigned_abs();
        let last = n % 10;
        let last_two = n % 100;
        let slavic_few = (2..=4).contains(&last) && !(12..=14).contains(&last_two);
        let language = locale.language();
        match language {
            "zh" | "yue" | "ja" | "ko" | "th" | "vi" | "id" | "ms" | "lo" | "km" | "my" => Other,
            "fr" | "es" | "pt" if n != 0 && n.is_multiple_of(1_000_000) => Many,
            "fr" if n == 0 => One,
            "pt" if n == 0 && !locale.as_str().split('-').any(|part| part == "PT") => One,
            "ru" | "uk" | "be" | "sr" | "bs" | "hr" => match last {
                1 if last_two != 11 => One,
                _ if slavic_few => Few,
                _ if matches!(language, "sr" | "bs" | "hr") => Other,
                _ => Many,
            },
            "pl" => match n {
                1 => One,
                _ if slavic_few => Few,
                _ => Many,
            },
            "ar" => match n {
                0 => Zero,
                1 => One,
                2 => Two,
                _ if (3..=10).contains(&last_two) => Few,
                _ if (11..=99).contains(&last_two) => Many,
                _ => Other,
            },
            "cs" | "sk" if (2..=4).contains(&n) => Few,
            _ if n == 1 => One,
            _ => Other,
        }
    }
}
