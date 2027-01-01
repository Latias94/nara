use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::{
    Error, Expr, Lit, LitBool, LitInt, LitStr, Result, Token, Type, bracketed,
    meta::ParseNestedMeta, parenthesized, punctuated::Punctuated, spanned::Spanned,
};

use crate::{initial_scalar_literal, set_once};

#[derive(Default)]
pub(super) struct Attributes(BTreeMap<String, (LitStr, AttributeValue)>);

impl Attributes {
    pub(super) fn parse(&mut self, meta: &ParseNestedMeta<'_>) -> Result<()> {
        let input;
        parenthesized!(input in meta.input);
        if input.is_empty() {
            return Err(meta.error("attr requires at least one key and value"));
        }
        while !input.is_empty() {
            let key: LitStr = input.parse()?;
            let name = key.value();
            // Match the portable identifier and count limits for catalog attributes.
            if name.len() > 128
                || !name
                    .bytes()
                    .next()
                    .is_some_and(|byte| byte.is_ascii_alphanumeric())
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
            {
                return Err(Error::new(key.span(), "invalid schema attribute key"));
            }
            if let Some((previous, _)) = self.0.get(&name) {
                let mut error = Error::new(
                    key.span(),
                    format!("duplicate schema attribute key {name:?}"),
                );
                error.combine(Error::new(previous.span(), "first declared here"));
                return Err(error);
            }
            if self.0.len() == 128 {
                return Err(Error::new(key.span(), "maximum 128 schema attributes"));
            }
            input.parse::<Token![=]>()?;
            let value = AttributeValue::parse(input.parse()?)?;
            self.0.insert(name, (key, value));
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }
        Ok(())
    }

    pub(super) fn tokens(&self, support: &TokenStream) -> TokenStream {
        if self.0.is_empty() {
            return TokenStream::new();
        }
        let entries = self.0.values().map(|(key, value)| {
            let value = value.tokens(support);
            quote!((#key, #value))
        });
        quote!(.with_attributes([#(#entries),*]))
    }
}

enum AttributeValue {
    Bool(LitBool),
    String(LitStr),
    I64(TokenStream),
    U64(TokenStream),
    F64(TokenStream),
}

impl AttributeValue {
    fn parse(value: Expr) -> Result<Self> {
        let invalid = || {
            Error::new_spanned(
                &value,
                "schema attribute value must be a bool, integer, float, or string literal",
            )
        };
        match initial_scalar_literal(&value).map_err(|_| invalid())? {
            Lit::Bool(literal) => Ok(Self::Bool(literal.clone())),
            Lit::Str(literal) => Ok(Self::String(literal.clone())),
            Lit::Int(literal) if matches!(literal.suffix(), "f32" | "f64") => Self::float(
                literal.base10_digits(),
                literal.suffix(),
                literal.span(),
                &value,
            ),
            Lit::Int(literal) => Self::integer(literal, &value),
            Lit::Float(literal) => Self::float(
                literal.base10_digits(),
                literal.suffix(),
                literal.span(),
                &value,
            ),
            _ => Err(invalid()),
        }
    }

    fn integer(literal: &LitInt, value: &Expr) -> Result<Self> {
        let (bits, signed) = match literal.suffix() {
            "i8" => (8, true),
            "i16" => (16, true),
            "i32" => (32, true),
            "" | "i64" => (64, true),
            "u8" => (8, false),
            "u16" => (16, false),
            "u32" => (32, false),
            "u64" => (64, false),
            _ => return Err(unsupported_suffix(literal.span())),
        };
        let negative = matches!(value, Expr::Unary(_));
        let outside_range = || {
            Error::new(
                literal.span(),
                "schema attribute integer is outside its type's range",
            )
        };
        let magnitude = literal
            .base10_parse::<u128>()
            .map_err(|_| outside_range())?;
        let maximum = if signed {
            (1_u128 << (bits - 1)) - u128::from(!negative)
        } else {
            (1_u128 << bits) - 1
        };
        if (!signed && negative) || magnitude > maximum {
            return Err(outside_range());
        }
        if !signed {
            Ok(Self::U64(quote!((#value) as ::core::primitive::u64)))
        } else if literal.suffix().is_empty() {
            Ok(Self::I64(quote!(#value)))
        } else {
            Ok(Self::I64(quote!((#value) as ::core::primitive::i64)))
        }
    }

    fn float(digits: &str, suffix: &str, span: Span, value: &Expr) -> Result<Self> {
        let finite = match suffix {
            "f32" => digits.parse::<f32>().map(f32::is_finite),
            "" | "f64" => digits.parse::<f64>().map(f64::is_finite),
            _ => return Err(unsupported_suffix(span)),
        }
        .map_err(|error| Error::new(span, error))?;
        if !finite {
            return Err(Error::new(span, "schema attribute float must be finite"));
        }
        if suffix == "f32" {
            Ok(Self::F64(quote!((#value) as ::core::primitive::f64)))
        } else {
            Ok(Self::F64(quote!(#value)))
        }
    }

    fn tokens(&self, support: &TokenStream) -> TokenStream {
        match self {
            Self::Bool(value) => quote!(#support::ComponentValue::Bool(#value)),
            Self::String(value) => {
                quote!(#support::ComponentValue::String(<::std::string::String as ::core::convert::From<_>>::from(#value)))
            }
            Self::I64(value) => quote!(#support::ComponentValue::I64(#value)),
            Self::U64(value) => quote!(#support::ComponentValue::U64(#value)),
            Self::F64(value) => quote!(#support::ComponentValue::f64(#value)?),
        }
    }
}

fn unsupported_suffix(span: Span) -> Error {
    Error::new(span, "unsupported numeric suffix for schema attribute")
}

pub(super) enum FieldDefault {
    Rust,
    Expression(Box<Expr>),
}

#[derive(Default)]
pub(super) struct FieldMetadata {
    pub(super) default: Option<FieldDefault>,
    pub(super) skip: Option<Span>,
    pub(super) read_only: Option<Span>,
    pub(super) color_srgb: Option<Span>,
    pub(super) choices: Option<Vec<LitStr>>,
    step: Option<Expr>,
    unit: Option<LitStr>,
    tooltip: Option<LitStr>,
    attributes: Attributes,
}

impl FieldMetadata {
    pub(super) fn parse(&mut self, meta: &ParseNestedMeta<'_>) -> Result<bool> {
        let span = meta.path.span();
        if meta.path.is_ident("default") {
            let default = if meta.input.peek(Token![=]) {
                FieldDefault::Expression(Box::new(meta.value()?.parse()?))
            } else {
                FieldDefault::Rust
            };
            set_once(&mut self.default, default, span, "default")?;
        } else if meta.path.is_ident("skip") {
            set_once(&mut self.skip, span, span, "skip")?;
        } else if meta.path.is_ident("read_only") {
            set_once(&mut self.read_only, span, span, "read_only")?;
        } else if meta.path.is_ident("color_srgb") {
            set_once(&mut self.color_srgb, span, span, "color_srgb")?;
        } else if meta.path.is_ident("step") {
            let step: Expr = meta.value()?.parse()?;
            let (digits, suffix) = match initial_scalar_literal(&step) {
                Ok(Lit::Int(v)) => (v.base10_digits(), v.suffix()),
                Ok(Lit::Float(v)) => (v.base10_digits(), v.suffix()),
                _ => return Err(meta.error("step must be a numeric literal")),
            };
            let positive = if suffix == "f32" {
                digits
                    .parse::<f32>()
                    .is_ok_and(|v| v.is_finite() && v > 0.0)
            } else {
                digits
                    .parse::<f64>()
                    .is_ok_and(|v| v.is_finite() && v > 0.0)
            };
            if !positive || matches!(step, Expr::Unary(_)) {
                return Err(Error::new_spanned(
                    &step,
                    "step must be finite and positive",
                ));
            }
            set_once(&mut self.step, step, span, "step")?;
        } else if meta.path.is_ident("unit") {
            set_once(&mut self.unit, meta.value()?.parse()?, span, "unit")?;
        } else if meta.path.is_ident("tooltip") {
            set_once(&mut self.tooltip, meta.value()?.parse()?, span, "tooltip")?;
        } else if meta.path.is_ident("attr") {
            self.attributes.parse(meta)?;
        } else if meta.path.is_ident("choices") {
            let input;
            if meta.input.peek(Token![=]) {
                let value = meta.value()?;
                bracketed!(input in value);
            } else {
                parenthesized!(input in meta.input);
            }
            let choices = Punctuated::<LitStr, Token![,]>::parse_terminated(&input)?
                .into_iter()
                .collect::<Vec<_>>();
            let mut unique = BTreeSet::new();
            if choices.is_empty()
                || choices.iter().any(|choice| {
                    let choice = choice.value();
                    choice.trim().is_empty() || !unique.insert(choice)
                })
            {
                return Err(meta.error("choices must contain unique nonempty string literals"));
            }
            set_once(&mut self.choices, choices, span, "choices")?;
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) fn has_editor_metadata(&self) -> bool {
        self.read_only.is_some()
            || self.color_srgb.is_some()
            || self.choices.is_some()
            || self.step.is_some()
            || self.unit.is_some()
            || self.tooltip.is_some()
            || !self.attributes.0.is_empty()
    }

    pub(super) fn tokens(&self, support: &TokenStream) -> TokenStream {
        let step = self
            .step
            .as_ref()
            .map(|step| quote!(.with_step(#support::ComponentFloat::new((#step) as ::core::primitive::f64)?)));
        let unit = self.unit.as_ref().map(|unit| quote!(.with_unit(#unit)));
        let tooltip = self
            .tooltip
            .as_ref()
            .map(|tooltip| quote!(.with_tooltip(#tooltip)));
        let choices = self
            .choices
            .as_ref()
            .map(|choices| quote!(.with_choices([#(#choices),*])));
        let attributes = self.attributes.tokens(support);
        quote!(#step #unit #tooltip #choices #attributes)
    }
}

pub(super) fn rust_default(default: Option<&FieldDefault>, ty: &Type) -> TokenStream {
    match default {
        Some(FieldDefault::Expression(expr)) => {
            quote!({ let field_default: #ty = #expr; field_default })
        }
        Some(FieldDefault::Rust) | None => quote!(<#ty as ::core::default::Default>::default()),
    }
}
