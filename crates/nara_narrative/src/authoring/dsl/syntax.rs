use super::{DialogueDslError, DialogueDslErrorKind, Result};
use crate::{
    CompareOp, MAX_COMMAND_ARGS, MAX_CONDITION_CHILDREN, MAX_CONDITION_DEPTH, NarrativeCommand,
    NarrativeCondition as Condition, NarrativeMutation, NarrativeValue,
    limits::{validate_identifier, validate_text},
};

// Parentheses consume parser stack but do not contribute to the validated AST depth.
const MAX_PARSE_DEPTH: usize = 4 * MAX_CONDITION_DEPTH;

fn identifier_len(text: &str) -> usize {
    text.find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '.')))
        .unwrap_or(text.len())
}

/// Byte offsets only come from UTF-8 pattern matches. Columns count Unicode scalars.
#[derive(Clone, Copy)]
pub(super) struct Cursor<'a> {
    pub line: usize,
    pub column: usize,
    pub rest: &'a str,
}

impl<'a> Cursor<'a> {
    pub fn new(line: usize, rest: &'a str) -> Self {
        let mut cursor = Self {
            line,
            column: 1,
            rest,
        };
        cursor.skip_space();
        cursor
    }

    pub fn error(self, kind: impl Into<DialogueDslErrorKind>) -> DialogueDslError {
        DialogueDslError {
            line: self.line,
            column: self.column,
            kind: kind.into(),
        }
    }

    fn skip_space(&mut self) {
        let trimmed = self.rest.trim_start();
        self.column += self.rest[..self.rest.len() - trimmed.len()].chars().count();
        self.rest = trimmed;
    }

    pub fn take(&mut self, len: usize) -> &'a str {
        let (part, rest) = self.rest.split_at(len);
        self.column += part.chars().count();
        self.rest = rest;
        self.skip_space();
        part.trim_end()
    }

    pub fn eat(&mut self, token: &str) -> bool {
        if !self.rest.starts_with(token) {
            return false;
        }
        self.take(token.len());
        true
    }

    pub fn expect(&mut self, token: &'static str) -> Result<()> {
        if self.eat(token) {
            Ok(())
        } else {
            Err(self.error(DialogueDslErrorKind::Expected(token)))
        }
    }

    pub fn end(self) -> Result<()> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(self.error("unexpected trailing input"))
        }
    }

    pub fn id(&mut self) -> Result<&'a str> {
        let len = identifier_len(self.rest);
        if len == 0 {
            return Err(self.error("expected identifier"));
        }
        let start = *self;
        let name = self.take(len);
        validate_identifier(name, "identifier").map_err(|err| start.error(err))?;
        Ok(name)
    }

    // A leading plus is allowed on numbers but isn't an identifier character.
    fn number_token(self) -> &'a str {
        let body = self.rest.strip_prefix('+').unwrap_or(self.rest);
        &self.rest[..self.rest.len() - body.len() + identifier_len(body)]
    }

    fn integer(&mut self) -> Result<i64> {
        let start = *self;
        self.take(self.number_token().len())
            .parse()
            .map_err(|_| start.error("expected signed 64-bit integer"))
    }

    fn value(&mut self, bare_text: bool) -> Result<NarrativeValue> {
        let start = *self;
        if self.rest.starts_with('"') {
            let mut escaped = false;
            for (i, c) in self.rest.char_indices().skip(1) {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    let text: String = ron::from_str(self.take(i + 1))
                        .map_err(|_| start.error("invalid quoted string"))?;
                    validate_text(&text, "string literal").map_err(|err| start.error(err))?;
                    return Ok(NarrativeValue::Text(text));
                }
            }
            return Err(start.error("unterminated string"));
        }
        if self
            .rest
            .starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | '+'))
        {
            let token = self.number_token();
            let digits = token.strip_prefix(['+', '-']).unwrap_or(token);
            if !bare_text || (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())) {
                return self.integer().map(NarrativeValue::Int);
            }
        }
        match self.id()? {
            "true" => Ok(true.into()),
            "false" => Ok(false.into()),
            name if bare_text => Ok(name.into()),
            _ => Err(start.error("expected a boolean, integer or quoted text")),
        }
    }

    /// Consume a label through its first closing bracket outside a glossary link.
    pub fn choice_label(&mut self) -> Result<&'a str> {
        let mut rest = self.rest;
        while let Some(i) = rest.find(['[', ']']) {
            rest = &rest[i..];
            if let Some(link) = rest.strip_prefix("[[") {
                let Some((_, after)) = link
                    .split_once(']')
                    .filter(|(_, after)| after.starts_with(']'))
                else {
                    return Err(self.error("unterminated glossary link in choice label"));
                };
                rest = &after[1..];
            } else if rest.starts_with(']') {
                let label = self.take(self.rest.len() - rest.len());
                self.expect("]")?;
                return Ok(label);
            } else {
                rest = &rest[1..];
            }
        }
        Err(self.error("unterminated choice label"))
    }

    pub fn guard(&mut self) -> Result<Condition> {
        self.expect("[if:")?;
        let start = *self;
        let condition = self.expression(0, false)?;
        self.expect("]")?;
        condition.validate().map_err(|err| start.error(err))?;
        Ok(condition)
    }

    // Parse OR over AND over unary expressions. Keep flat chains flat in the graph.
    fn expression(&mut self, depth: usize, and: bool) -> Result<Condition> {
        let operand = |input: &mut Self| {
            if and {
                input.unary(depth)
            } else {
                input.expression(depth, true)
            }
        };
        let first = operand(self)?;
        let op = if and { "&&" } else { "||" };
        if !self.rest.starts_with(op) {
            return Ok(first);
        }
        let mut children = vec![first];
        while self.eat(op) {
            if children.len() == MAX_CONDITION_CHILDREN {
                return Err(self.error("too many operands in condition"));
            }
            children.push(operand(self)?);
        }
        Ok(if and {
            Condition::All(children)
        } else {
            Condition::Any(children)
        })
    }

    fn unary(&mut self, depth: usize) -> Result<Condition> {
        // Bound parser recursion before descending, even for redundant parentheses.
        if depth > MAX_PARSE_DEPTH {
            return Err(self.error("condition nesting limit exceeded"));
        }
        if self.eat("!") {
            return Ok(Condition::Not(Box::new(self.unary(depth + 1)?)));
        }
        if self.eat("(") {
            let inner = self.expression(depth + 1, false)?;
            self.expect(")")?;
            return Ok(inner);
        }
        let key = self.id()?.to_owned();
        match key.as_str() {
            "true" => return Ok(Condition::All(Vec::new())),
            "false" => return Ok(Condition::Any(Vec::new())),
            _ => {}
        }
        if self.eat("==") {
            return Ok(Condition::Equals {
                key,
                value: self.value(false)?,
            });
        }
        if self.eat("!=") {
            return Ok(Condition::NotEquals {
                key,
                value: self.value(false)?,
            });
        }
        for (token, op) in [
            (">=", CompareOp::Ge),
            ("<=", CompareOp::Le),
            (">", CompareOp::Gt),
            ("<", CompareOp::Lt),
        ] {
            if self.eat(token) {
                return Ok(Condition::IntCompare {
                    key,
                    op,
                    rhs: self.integer()?,
                });
            }
        }
        Ok(Condition::FlagSet(key))
    }

    pub fn mutation(&mut self, verb: &str) -> Result<NarrativeMutation> {
        let key = self.id()?.to_owned();
        let mutation = match verb {
            "set" => {
                self.expect("=")?;
                NarrativeMutation::Set {
                    key,
                    value: self.value(false)?,
                }
            }
            "add" => NarrativeMutation::Increment {
                key,
                delta: self.integer()?,
            },
            "clear" => NarrativeMutation::Clear { key },
            _ => return Err(self.error("unknown mutation")),
        };
        self.end()?;
        Ok(mutation)
    }

    pub fn command(&mut self) -> Result<NarrativeCommand> {
        let mut command = NarrativeCommand::new(self.id()?);
        self.expect("(")?;
        if !self.eat(")") {
            loop {
                let start = *self;
                if command.args.len() == MAX_COMMAND_ARGS {
                    return Err(start.error("too many command arguments"));
                }
                let mut probe = start;
                let name = if let Ok(name) = probe.id()
                    && probe.eat("=")
                {
                    *self = probe;
                    name.to_owned()
                } else {
                    format!("arg{}", command.args.len())
                };
                let value = self.value(true)?;
                if command.args.insert(name, value).is_some() {
                    return Err(start.error("duplicate command argument"));
                }
                if self.eat(")") {
                    break;
                }
                self.expect(",")?;
            }
        }
        self.end()?;
        Ok(command)
    }
}
