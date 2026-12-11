use std::borrow::Cow;

/// An invalid CSV record. Record numbers start at one and include the header.
#[derive(Debug, thiserror::Error)]
#[error("CSV record {record}: {message}")]
pub struct CsvError {
    pub record: usize,
    pub message: String,
}

impl CsvError {
    pub(crate) fn new(record: usize, message: impl Into<String>) -> Self {
        Self {
            record,
            message: message.into(),
        }
    }
}

pub(crate) struct Field<'a> {
    pub text: Cow<'a, str>,
    quoted: bool,
}

impl Field<'_> {
    pub(crate) fn is_missing(&self) -> bool {
        self.text.is_empty() && !self.quoted
    }
}

pub(crate) struct Records<'a> {
    rest: &'a str,
    record: usize,
}

impl<'a> Records<'a> {
    pub(crate) fn new(csv: &'a str) -> Self {
        Self {
            rest: csv.strip_prefix('\u{feff}').unwrap_or(csv),
            record: 0,
        }
    }

    pub(crate) fn next_record(
        &mut self,
        max_fields: usize,
    ) -> Result<Option<Vec<Field<'a>>>, CsvError> {
        if self.rest.is_empty() {
            return Ok(None);
        }
        self.record += 1;
        let mut fields = Vec::new();
        loop {
            if fields.len() == max_fields {
                return Err(self.error(format!("expected at most {max_fields} fields")));
            }
            fields.push(self.field()?);
            if let Some(rest) = self.rest.strip_prefix(',') {
                self.rest = rest;
                continue;
            }
            if let Some(rest) = self
                .rest
                .strip_prefix("\r\n")
                .or_else(|| self.rest.strip_prefix('\n'))
            {
                self.rest = rest;
            } else if !self.rest.is_empty() {
                return Err(self.error("expected a comma or record ending after the field"));
            }
            return Ok(Some(fields));
        }
    }

    pub(crate) fn error(&self, message: impl Into<String>) -> CsvError {
        CsvError::new(self.record.max(1), message)
    }

    fn field(&mut self) -> Result<Field<'a>, CsvError> {
        let Some(mut quoted) = self.rest.strip_prefix('"') else {
            let end = self
                .rest
                .find([',', '\r', '\n', '"'])
                .unwrap_or(self.rest.len());
            let (text, rest) = self.rest.split_at(end);
            self.rest = rest;
            return Ok(Field {
                text: Cow::Borrowed(text),
                quoted: false,
            });
        };
        let mut decoded = String::new();
        while let Some((text, after_quote)) = quoted.split_once('"') {
            if let Some(rest) = after_quote.strip_prefix('"') {
                decoded.push_str(text);
                decoded.push('"');
                quoted = rest;
            } else {
                self.rest = after_quote;
                let text = if decoded.is_empty() {
                    Cow::Borrowed(text)
                } else {
                    decoded.push_str(text);
                    Cow::Owned(decoded)
                };
                return Ok(Field { text, quoted: true });
            }
        }
        Err(self.error("unterminated quoted field"))
    }
}
