use std::{
    collections::{BTreeMap, btree_map::Entry},
    iter::Peekable,
};

use super::{
    LocEntry, LocaleId, LocalizationCatalogError, LocalizationCatalogSource,
    LocalizationSourceError, MAX_LOC_ENTRIES, MAX_LOCALIZATION_SOURCE_BYTES, PluralCategory,
    source::parse_locale,
};

const CONTEXT_SEPARATOR: char = '\x04';

/// Parses a UTF-8 gettext catalog. Keys use `msgid`, or `msgctxt\x04msgid` when a context is present.
/// Metadata, obsolete and fuzzy messages, and messages with empty translations are skipped.
///
/// Plural indices follow the conventional gettext order for the locale's built-in cardinal
/// rules. The `Plural-Forms` header is metadata. For languages whose gettext order ends in
/// `Many`, the last translation also supplies the required `Other` fallback.
pub fn parse_po_localization(
    po: &str,
    locale: &str,
) -> Result<LocalizationCatalogSource, LocalizationSourceError> {
    if po.len() > MAX_LOCALIZATION_SOURCE_BYTES {
        return Err(LocalizationSourceError::SourceTooLarge);
    }
    let locale = parse_locale(locale)?;
    let categories = plural_categories(&locale);
    let mut entries = BTreeMap::new();
    let mut pending = Message::default();
    let po = po.strip_prefix('\u{feff}').unwrap_or(po);
    for (index, line) in po.lines().enumerate() {
        let number = index + 1;
        let line = line.trim();
        if line.is_empty() || (line.starts_with('#') && pending.has_translation()) {
            finish(&mut pending, &mut entries, categories)?;
        }
        if line.is_empty() {
            continue;
        }
        if line.starts_with("#~") {
            finish(&mut pending, &mut entries, categories)?;
        } else if let Some(flags) = line.strip_prefix("#,") {
            pending.fuzzy |= flags.split(',').any(|flag| flag.trim() == "fuzzy");
        } else if line.starts_with('"') {
            pending.append(line, number)?;
        } else if !line.starts_with('#') {
            let (directive, text) = line
                .split_once(char::is_whitespace)
                .ok_or_else(|| po_error(number, "expected a directive and quoted string"))?;
            let field = Field::parse(directive)
                .ok_or_else(|| po_error(number, "unknown PO directive or invalid plural index"))?;
            if matches!(field, Field::Context | Field::Id) && pending.has_translation() {
                finish(&mut pending, &mut entries, categories)?;
            }
            pending.start(field, text.trim_start(), number)?;
        }
    }
    finish(&mut pending, &mut entries, categories)?;
    LocalizationCatalogSource::from_entries(locale, Vec::new(), entries)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Field {
    Context,
    Id,
    PluralId,
    Text,
    Indexed(u8),
}

impl Field {
    fn parse(directive: &str) -> Option<Self> {
        Some(match directive {
            "msgctxt" => Self::Context,
            "msgid" => Self::Id,
            "msgid_plural" => Self::PluralId,
            "msgstr" => Self::Text,
            _ => {
                let index = directive.strip_prefix("msgstr[")?.strip_suffix(']')?;
                if !index.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                Self::Indexed(index.parse().ok()?)
            }
        })
    }
}

#[derive(Default)]
struct Message {
    line: usize,
    active: Option<Field>,
    fuzzy: bool,
    fields: BTreeMap<Field, Vec<u8>>,
}

impl Message {
    fn has_translation(&self) -> bool {
        matches!(self.active, Some(Field::Text | Field::Indexed(_)))
    }

    fn start(
        &mut self,
        field: Field,
        text: &str,
        line: usize,
    ) -> Result<(), LocalizationSourceError> {
        use Field::{Context, Id, Indexed, PluralId, Text};
        if !matches!(
            (self.active, field),
            (None, Context | Id)
                | (Some(Context), Id)
                | (Some(Id), PluralId | Text)
                | (Some(PluralId | Indexed(_)), Indexed(_))
        ) {
            return Err(po_error(line, "unexpected directive in this message"));
        }
        let Entry::Vacant(entry) = self.fields.entry(field) else {
            return Err(po_error(line, "duplicate directive in this message"));
        };
        if self.active.is_none() {
            self.line = line;
        }
        append_quoted(entry.insert(Vec::new()), text).map_err(|message| po_error(line, message))?;
        self.active = Some(field);
        Ok(())
    }

    fn append(&mut self, text: &str, line: usize) -> Result<(), LocalizationSourceError> {
        let value = self
            .active
            .and_then(|field| self.fields.get_mut(&field))
            .ok_or_else(|| po_error(line, "quoted continuation without a directive"))?;
        append_quoted(value, text).map_err(|message| po_error(line, message))
    }

    fn into_entry(
        self,
        categories: &[PluralCategory],
    ) -> Result<Option<(String, LocEntry)>, LocalizationSourceError> {
        if self.fields.is_empty() || self.fuzzy {
            return Ok(None);
        }
        let error = |message| po_error(self.line, message);
        let mut fields = self
            .fields
            .into_iter()
            .map(|(field, bytes)| {
                let text = String::from_utf8(bytes)
                    .map_err(|_| error("string escapes do not form UTF-8"))?;
                Ok((field, text))
            })
            .collect::<Result<BTreeMap<_, _>, LocalizationSourceError>>()?;
        let id = fields
            .remove(&Field::Id)
            .ok_or_else(|| error("missing msgid"))?;
        let context = fields.remove(&Field::Context);
        let has_plural = match fields.remove(&Field::PluralId) {
            Some(plural) if plural.is_empty() => return Err(error("empty msgid_plural")),
            Some(_) => true,
            None => false,
        };
        if id.is_empty() && context.is_none() && !has_plural && fields.contains_key(&Field::Text) {
            return Ok(None); // The empty msgid is the gettext metadata record.
        }
        if id.is_empty() {
            return Err(error("empty msgid"));
        }
        if id.contains(CONTEXT_SEPARATOR)
            || context
                .as_ref()
                .is_some_and(|text| text.contains(CONTEXT_SEPARATOR))
        {
            return Err(error(
                "msgid and msgctxt cannot contain the context separator",
            ));
        }
        let entry = if has_plural {
            if fields.len() != categories.len() {
                return Err(error("plural translation count does not match the locale"));
            }
            let mut forms = BTreeMap::new();
            for (index, ((field, translation), &category)) in
                fields.into_iter().zip(categories).enumerate()
            {
                if !matches!(field, Field::Indexed(number) if usize::from(number) == index) {
                    return Err(error("plural indices must be contiguous from zero"));
                }
                forms.insert(category, translation);
            }
            if !forms.contains_key(&PluralCategory::Other)
                && let Some(last) = categories
                    .last()
                    .and_then(|category| forms.get(category))
                    .cloned()
            {
                forms.insert(PluralCategory::Other, last);
            }
            if forms.values().any(String::is_empty) {
                return Ok(None);
            }
            LocEntry::Plural(forms)
        } else {
            let text = fields
                .remove(&Field::Text)
                .ok_or_else(|| error("missing msgstr"))?;
            if text.is_empty() {
                return Ok(None);
            }
            LocEntry::Text(text)
        };
        let key = match context {
            Some(mut context) => {
                context.push(CONTEXT_SEPARATOR);
                context.push_str(&id);
                context
            }
            None => id,
        };
        Ok(Some((key, entry)))
    }
}

fn finish(
    pending: &mut Message,
    entries: &mut BTreeMap<String, LocEntry>,
    categories: &[PluralCategory],
) -> Result<(), LocalizationSourceError> {
    let line = pending.line;
    if let Some((key, value)) = std::mem::take(pending).into_entry(categories)? {
        if entries.len() == MAX_LOC_ENTRIES {
            return Err(LocalizationCatalogError::TooManyEntries.into());
        }
        match entries.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(value);
            }
            Entry::Occupied(entry) => {
                return Err(po_error(
                    line,
                    format!("duplicate message '{}'", entry.key()),
                ));
            }
        }
    }
    Ok(())
}

fn plural_categories(locale: &LocaleId) -> &'static [PluralCategory] {
    use PluralCategory::{Few, Many, One, Other, Two, Zero};
    match locale.language() {
        "zh" | "yue" | "ja" | "ko" | "th" | "vi" | "id" | "ms" | "lo" | "km" | "my" => &[Other],
        "ru" | "uk" | "be" | "pl" => &[One, Few, Many],
        "sr" | "bs" | "hr" | "cs" | "sk" => &[One, Few, Other],
        "ar" => &[Zero, One, Two, Few, Many, Other],
        _ => &[One, Other],
    }
}

fn append_quoted(output: &mut Vec<u8>, text: &str) -> Result<(), &'static str> {
    let text = text.strip_prefix('"').ok_or("expected a quoted string")?;
    let mut input = text.bytes().peekable();
    while let Some(byte) = input.next() {
        let decoded = match byte {
            b'"' if input.all(|byte| byte.is_ascii_whitespace()) => return Ok(()),
            b'"' => return Err("unexpected text after the quoted string"),
            b'\\' => match input.next().ok_or("unterminated escape")? {
                byte @ (b'"' | b'\'' | b'?' | b'\\') => byte,
                b'a' => 7,
                b'b' => 8,
                b'f' => 12,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'v' => 11,
                b'x' => escaped_byte(&mut input, None, 16, usize::MAX)?,
                byte @ b'0'..=b'7' => escaped_byte(&mut input, Some(byte - b'0'), 8, 3)?,
                _ => return Err("unknown string escape"),
            },
            byte => byte,
        };
        if decoded == 0 {
            return Err("NUL in quoted string");
        }
        output.push(decoded);
    }
    Err("unterminated quoted string")
}

fn escaped_byte(
    input: &mut Peekable<impl Iterator<Item = u8>>,
    first: Option<u8>,
    radix: u32,
    max_digits: usize,
) -> Result<u8, &'static str> {
    let mut digits = usize::from(first.is_some());
    let mut value = first.unwrap_or(0);
    while digits < max_digits
        && let Some(digit) = input
            .peek()
            .and_then(|&byte| char::from(byte).to_digit(radix))
    {
        input.next();
        digits += 1;
        value =
            u8::try_from(u32::from(value) * radix + digit).map_err(|_| "byte escape overflows")?;
    }
    if digits == 0 {
        return Err("expected digits in byte escape");
    }
    Ok(value)
}

fn po_error(line: usize, message: impl Into<String>) -> LocalizationSourceError {
    LocalizationSourceError::Po {
        line,
        message: message.into(),
    }
}
