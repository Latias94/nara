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

/// Parsed translation payload of a single gettext `.po` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoTranslation {
    /// Singular message (`msgstr`).
    Singular(String),
    /// Plural message (`msgid_plural` + `msgstr[n]` indexed contiguously from `0`).
    Plural {
        plural_id: String,
        forms: BTreeMap<u8, String>,
    },
}

/// One validated message entry parsed from a UTF-8 gettext `.po` catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoEntry {
    /// 1-based line number where this entry began.
    pub line: usize,
    /// Optional `msgctxt` disambiguation context.
    pub context: Option<String>,
    /// Message identifier (`msgid`). Empty without context or plural denotes the catalog header.
    pub id: String,
    /// Whether the entry carried a `#, fuzzy` flag.
    pub fuzzy: bool,
    /// Decoded singular or plural translation strings.
    pub translation: PoTranslation,
}

impl PoEntry {
    /// Returns `true` if this entry is the gettext catalog header (`msgid ""` without context or plural).
    #[must_use]
    pub fn is_header(&self) -> bool {
        self.id.is_empty()
            && self.context.is_none()
            && matches!(self.translation, PoTranslation::Singular(_))
    }
}

/// Parses all active (non-obsolete) entries from a UTF-8 gettext `.po` catalog without
/// locale-specific `Plural-Forms` validation or catalog entry limits.
///
/// Fuzzy non-header messages are skipped; fuzzy headers are retained so callers such as
/// [`parse_po_localization`] can still validate `Plural-Forms`.
pub fn parse_po_entries(po: &str) -> Result<Vec<PoEntry>, LocalizationSourceError> {
    let mut entries = Vec::new();
    visit_po_entries(po, |entry| {
        entries.push(entry);
        Ok(())
    })?;
    Ok(entries)
}

fn visit_po_entries(
    po: &str,
    mut visit: impl FnMut(PoEntry) -> Result<(), LocalizationSourceError>,
) -> Result<(), LocalizationSourceError> {
    let mut pending = Message::default();
    let po = po.strip_prefix('\u{feff}').unwrap_or(po);
    for (index, line) in po.lines().enumerate() {
        let number = index + 1;
        let line = line.trim();
        if line.is_empty() || (line.starts_with('#') && pending.has_translation()) {
            flush_po_entry(&mut pending, &mut visit)?;
        }
        if line.is_empty() {
            continue;
        }
        if line.starts_with("#~") {
            flush_po_entry(&mut pending, &mut visit)?;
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
                flush_po_entry(&mut pending, &mut visit)?;
            }
            pending.start(field, text.trim_start(), number)?;
        }
    }
    flush_po_entry(&mut pending, &mut visit)?;
    Ok(())
}

/// Parses a UTF-8 gettext catalog. Keys use `msgid`, or `msgctxt\x04msgid` when a context is present.
/// Metadata, obsolete and fuzzy messages, and messages with empty translations are skipped.
///
/// Plural indices follow the conventional gettext order for the locale's built-in cardinal
/// rules. When present, `Plural-Forms` must declare a supported rule in that order.
/// For languages whose gettext order ends in `Many`, the last translation also supplies the
/// required `Other` fallback.
pub fn parse_po_localization(
    po: &str,
    locale: &str,
) -> Result<LocalizationCatalogSource, LocalizationSourceError> {
    if po.len() > MAX_LOCALIZATION_SOURCE_BYTES {
        return Err(LocalizationSourceError::SourceTooLarge);
    }
    let locale = parse_locale(locale)?;
    let mut plurals = PluralRules {
        locale: &locale,
        header_seen: false,
    };
    let mut entries = BTreeMap::new();
    visit_po_entries(po, |entry| {
        let line = entry.line;
        let error = |message| po_error(line, message);
        if entry.is_header() {
            if let PoTranslation::Singular(header) = &entry.translation {
                plurals.validate_header(header, line)?;
            }
            return Ok(());
        }
        if entry.id.contains(CONTEXT_SEPARATOR)
            || entry
                .context
                .as_ref()
                .is_some_and(|text| text.contains(CONTEXT_SEPARATOR))
        {
            return Err(error(
                "msgid and msgctxt cannot contain the context separator",
            ));
        }
        let loc_entry = match entry.translation {
            PoTranslation::Singular(text) => {
                if text.is_empty() {
                    return Ok(());
                }
                LocEntry::Text(text)
            }
            PoTranslation::Plural { forms: raw, .. } => {
                let categories = plural_categories(plurals.locale);
                if raw.len() != categories.len() {
                    return Err(error("plural translation count does not match the locale"));
                }
                let mut forms = BTreeMap::new();
                for ((_, translation), &category) in raw.into_iter().zip(categories) {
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
                    return Ok(());
                }
                LocEntry::Plural(forms)
            }
        };
        let key = match entry.context {
            Some(mut context) => {
                context.push(CONTEXT_SEPARATOR);
                context.push_str(&entry.id);
                context
            }
            None => entry.id,
        };
        if entries.len() == MAX_LOC_ENTRIES {
            return Err(LocalizationCatalogError::TooManyEntries.into());
        }
        match entries.entry(key) {
            Entry::Vacant(slot) => {
                slot.insert(loc_entry);
            }
            Entry::Occupied(slot) => {
                return Err(po_error(
                    line,
                    format!("duplicate message '{}'", slot.key()),
                ));
            }
        }
        Ok(())
    })?;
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

    fn into_po_entry(self) -> Result<Option<PoEntry>, LocalizationSourceError> {
        if self.fields.is_empty()
            || self.fuzzy && !self.fields.get(&Field::Id).is_some_and(Vec::is_empty)
        {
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
        let plural_id = match fields.remove(&Field::PluralId) {
            Some(plural) if plural.is_empty() => return Err(error("empty msgid_plural")),
            other => other,
        };
        if id.is_empty() && (context.is_some() || plural_id.is_some()) {
            return Err(error("empty msgid"));
        }
        let translation = if let Some(plural_id) = plural_id {
            if fields.is_empty() {
                return Err(error("missing plural msgstr"));
            }
            let mut forms = BTreeMap::new();
            for (expected, (field, translation)) in fields.into_iter().enumerate() {
                let Field::Indexed(number) = field else {
                    return Err(error("unexpected directive in plural message"));
                };
                if usize::from(number) != expected {
                    return Err(error("plural indices must be contiguous from zero"));
                }
                forms.insert(number, translation);
            }
            PoTranslation::Plural { plural_id, forms }
        } else {
            let text = fields
                .remove(&Field::Text)
                .ok_or_else(|| error("missing msgstr"))?;
            PoTranslation::Singular(text)
        };
        Ok(Some(PoEntry {
            line: self.line,
            context,
            id,
            fuzzy: self.fuzzy,
            translation,
        }))
    }
}

fn flush_po_entry(
    pending: &mut Message,
    visit: &mut impl FnMut(PoEntry) -> Result<(), LocalizationSourceError>,
) -> Result<(), LocalizationSourceError> {
    if let Some(entry) = std::mem::take(pending).into_po_entry()? {
        visit(entry)?;
    }
    Ok(())
}

struct PluralRules<'a> {
    locale: &'a LocaleId,
    header_seen: bool,
}

impl PluralRules<'_> {
    fn validate_header(
        &mut self,
        header: &str,
        line: usize,
    ) -> Result<(), LocalizationSourceError> {
        for forms in header.lines().filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("Plural-Forms")
                .then_some(value)
        }) {
            if std::mem::replace(&mut self.header_seen, true) {
                return Err(po_error(line, "duplicate Plural-Forms header"));
            }
            let malformed = || {
                po_error(
                    line,
                    "expected Plural-Forms with nplurals and plural assignments",
                )
            };
            let mut count = None;
            let mut expression = None;
            let forms = forms.trim();
            for assignment in forms.strip_suffix(';').unwrap_or(forms).split(';') {
                let (name, value) = assignment.split_once('=').ok_or_else(malformed)?;
                match name.trim() {
                    "nplurals" if count.is_none() => {
                        count = Some(value.trim().parse::<usize>().map_err(|_| malformed())?)
                    }
                    "plural" if expression.is_none() => expression = Some(value.trim()),
                    _ => return Err(malformed()),
                }
            }
            let (Some(count), Some(expression)) = (count, expression) else {
                return Err(malformed());
            };
            if count != plural_categories(self.locale).len() {
                return Err(po_error(
                    line,
                    format!(
                        "Plural-Forms nplurals={count} does not match locale {}",
                        self.locale
                    ),
                ));
            }
            // Match supported gettext rules without evaluating arbitrary expressions.
            if !supported_plural_expression(self.locale, expression) {
                return Err(po_error(
                    line,
                    format!(
                        "unsupported Plural-Forms expression for {}: {:.256}",
                        self.locale, expression
                    ),
                ));
            }
        }
        Ok(())
    }
}

fn supported_plural_expression(locale: &LocaleId, expression: &str) -> bool {
    // All accepted formulas are short ASCII literals. Bound normalization and peeling
    // even when an otherwise valid formula is wrapped in redundant parentheses.
    const MAX_EXPRESSION_BYTES: usize = 256;
    let compact: String = expression
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .take(MAX_EXPRESSION_BYTES + 1)
        .collect();
    if compact.len() > MAX_EXPRESSION_BYTES {
        return false;
    }
    let mut expression = compact.as_str();
    while let Some(inner) = expression
        .strip_prefix('(')
        .and_then(|text| text.strip_suffix(')'))
    {
        let mut depth = 0_i32;
        if !inner.bytes().all(|token| {
            depth += i32::from(token == b'(') - i32::from(token == b')');
            depth >= 0
        }) || depth != 0
        {
            break;
        }
        expression = inner;
    }
    match locale.language() {
        "zh" | "yue" | "ja" | "ko" | "th" | "vi" | "id" | "ms" | "lo" | "km" | "my" => {
            expression == "0"
        }
        "fr" => expression == "n>1",
        "pt" if !locale.as_str().split('-').any(|part| part == "PT") => expression == "n>1",
        "ru" | "uk" | "be" | "sr" | "bs" | "hr" => {
            expression == "n%10==1&&n%100!=11?0:n%10>=2&&n%10<=4&&(n%100<12||n%100>14)?1:2"
                || expression == "n%10==1&&n%100!=11?0:n%10>=2&&n%10<=4&&(n%100<10||n%100>=20)?1:2"
        }
        "pl" => expression == "n==1?0:n%10>=2&&n%10<=4&&(n%100<12||n%100>14)?1:2",
        "cs" | "sk" => {
            expression == "n==1?0:n>=2&&n<=4?1:2" || expression == "n==1?0:(n>=2&&n<=4)?1:2"
        }
        "ar" => {
            expression == "n==0?0:n==1?1:n==2?2:n%100>=3&&n%100<=10?3:n%100>=11&&n%100<=99?4:5"
                || expression == "n==0?0:n==1?1:n==2?2:n%100>=3&&n%100<=10?3:n%100>=11?4:5"
        }
        _ => expression == "n!=1" || expression == "n==1?0:1",
    }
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
