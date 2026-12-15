use std::collections::BTreeMap;

use nara_core::wire::{BoundedByteWriter, ByteReader, WireError};

use super::{
    LocEntry, LocaleId, LocalizationCatalog, LocalizationCatalogError, MAX_FALLBACKS,
    MAX_LOC_ENTRIES, PluralCategory,
};

const MAGIC: [u8; 4] = *b"NLOC";
const VERSION: u16 = 1;
pub const MAX_LOC_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CookedLocalizationError {
    #[error("unsupported NLOC version {0}")]
    UnsupportedVersion(u16),
    #[error("NLOC payload exceeds {MAX_LOC_BYTES} bytes")]
    TooLarge,
    #[error("invalid NLOC payload: {0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Catalog(#[from] LocalizationCatalogError),
    #[error("could not allocate NLOC output")]
    Allocate(#[from] std::collections::TryReserveError),
}

type Result<T> = std::result::Result<T, CookedLocalizationError>;
use CookedLocalizationError::Invalid;

impl LocalizationCatalog {
    /// Encodes NLOC v1. Integers are little-endian and UTF-8 strings have `u32` byte lengths.
    /// After `NLOC` and version `u16`, the payload stores the locale, a `u32`-counted fallback
    /// list in priority order, and `u32`-counted entries in UTF-8 key order. Each key has a `u8`
    /// tag (0 for text, 1 for plural). A plural has a `u8` count followed by `(u8 tag, text)`
    /// pairs in ascending tag order.
    pub fn encode_cooked(&self) -> Result<Vec<u8>> {
        let mut writer = Writer(BoundedByteWriter::new(MAX_LOC_BYTES));
        writer.put(&MAGIC)?;
        writer.put(&VERSION.to_le_bytes())?;
        writer.text(self.locale().as_str())?;
        writer.count(self.fallbacks().len())?;
        for fallback in self.fallbacks() {
            writer.text(fallback.as_str())?;
        }
        writer.count(self.len())?;
        for (key, entry) in self.entries() {
            writer.text(key)?;
            match entry {
                LocEntry::Text(text) => {
                    writer.put(&[0])?;
                    writer.text(text)?;
                }
                LocEntry::Plural(forms) => {
                    writer.put(&[1])?;
                    writer
                        .0
                        .put_len_u8(forms.len())
                        .map_err(|_| CookedLocalizationError::TooLarge)?;
                    for (&category, text) in forms {
                        writer.put(&[category as u8])?;
                        writer.text(text)?;
                    }
                }
            }
        }
        Ok(writer.0.into_bytes())
    }

    /// Validates size, ordering, locale tags, templates and exact input consumption.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_LOC_BYTES {
            return Err(CookedLocalizationError::TooLarge);
        }
        let mut reader = Reader(ByteReader::new(bytes));
        if reader.array()? != MAGIC {
            return Err(Invalid("incorrect magic"));
        }
        let version = u16::from_le_bytes(reader.array()?);
        if version != VERSION {
            return Err(CookedLocalizationError::UnsupportedVersion(version));
        }
        let locale = reader.locale()?;
        let fallback_count = reader.count(MAX_FALLBACKS, 5)?;
        let fallbacks = (0..fallback_count)
            .map(|_| reader.locale())
            .collect::<Result<_>>()?;
        let entry_count = reader.count(MAX_LOC_ENTRIES, 10)?;
        let mut entries = BTreeMap::<String, LocEntry>::new();
        for _ in 0..entry_count {
            let key = reader.text()?;
            if entries
                .last_key_value()
                .is_some_and(|(last, _)| last.as_str() >= key)
            {
                return Err(Invalid("keys must be sorted and unique"));
            }
            let entry = match reader.byte()? {
                0 => LocEntry::Text(reader.text()?.to_owned()),
                1 => LocEntry::Plural(reader.plurals()?),
                _ => return Err(Invalid("unknown entry tag")),
            };
            entries.insert(key.to_owned(), entry);
        }
        if !reader.0.is_empty() {
            return Err(Invalid("trailing bytes"));
        }
        Ok(Self::new(locale, fallbacks, entries)?)
    }
}

struct Reader<'a>(ByteReader<'a>);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        self.0.take(len).map_err(|_| Invalid("truncated payload"))
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.0.array().map_err(|_| Invalid("truncated payload"))
    }

    fn byte(&mut self) -> Result<u8> {
        self.0.u8().map_err(|_| Invalid("truncated payload"))
    }

    fn count(&mut self, limit: usize, min_bytes: usize) -> Result<usize> {
        let count = self.0.u32().map_err(|_| Invalid("truncated payload"))? as usize;
        if count > limit || count > self.0.remaining() / min_bytes {
            return Err(Invalid("count exceeds limit or remaining payload"));
        }
        Ok(count)
    }

    fn text(&mut self) -> Result<&'a str> {
        let len = self.0.u32().map_err(|_| Invalid("truncated payload"))? as usize;
        std::str::from_utf8(self.take(len)?).map_err(|_| Invalid("invalid UTF-8"))
    }

    fn locale(&mut self) -> Result<LocaleId> {
        let text = self.text()?;
        let locale = LocaleId::parse(text).map_err(|_| Invalid("invalid locale tag"))?;
        if locale.as_str() != text {
            return Err(Invalid("expected a canonical locale tag"));
        }
        Ok(locale)
    }

    fn plurals(&mut self) -> Result<BTreeMap<PluralCategory, String>> {
        let count = usize::from(self.byte()?);
        if count > PluralCategory::CATEGORIES.len() || count > self.0.remaining() / 5 {
            return Err(Invalid("plural count exceeds limit or remaining payload"));
        }
        let mut forms = BTreeMap::new();
        for _ in 0..count {
            let category = PluralCategory::CATEGORIES
                .get(usize::from(self.byte()?))
                .copied()
                .ok_or(Invalid("unknown plural tag"))?;
            if forms
                .last_key_value()
                .is_some_and(|(last, _)| *last >= category)
            {
                return Err(Invalid("plural tags must be sorted and unique"));
            }
            forms.insert(category, self.text()?.to_owned());
        }
        Ok(forms)
    }
}

struct Writer(BoundedByteWriter);

impl Writer {
    fn put(&mut self, bytes: &[u8]) -> Result<()> {
        self.0.put_bytes(bytes).map_err(|err| match err {
            WireError::LimitExceeded { .. } | WireError::IntegerOverflow => {
                CookedLocalizationError::TooLarge
            }
            _ => Invalid("could not allocate NLOC output"),
        })
    }

    fn count(&mut self, len: usize) -> Result<()> {
        self.0
            .put_len_u32(len)
            .map_err(|_| CookedLocalizationError::TooLarge)
    }

    fn text(&mut self, text: &str) -> Result<()> {
        self.count(text.len())?;
        self.put(text.as_bytes())
    }
}
