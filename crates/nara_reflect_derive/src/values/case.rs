use super::*;

pub(super) enum Style {
    Unit,
    Tuple,
    Named,
}

pub(super) struct Case {
    pub(super) tag: Option<(Ident, u16)>,
    pub(super) style: Style,
    pub(super) fields: Vec<PersistentField>,
    skipped: Vec<PersistentField>,
}

impl Case {
    pub(super) fn new(name: &Ident, tag: Option<(Ident, u16)>, fields: Fields) -> Result<Self> {
        let (style, fields) = match fields {
            Fields::Unit => (Style::Unit, Vec::new()),
            Fields::Named(fields) => (Style::Named, fields.named.into_iter().collect()),
            Fields::Unnamed(mut fields) if fields.unnamed.len() == 1 => {
                let mut field = fields
                    .unnamed
                    .pop()
                    .expect("one payload field")
                    .into_value();
                field.ident = Some(Ident::new("payload", field.ty.span()));
                (Style::Tuple, vec![field])
            }
            Fields::Unnamed(fields) => {
                return Err(Error::new_spanned(
                    fields,
                    "schema enum tuple variants must have exactly one field",
                ));
            }
        };
        let mut active = Vec::new();
        let mut skipped = Vec::new();
        let mut seen = BTreeMap::new();
        for mut field in fields {
            ReplaceSelf(name).visit_type_mut(&mut field.ty);
            let mut field = parse_field(field, None)?;
            if matches!(style, Style::Tuple)
                && let Some(default) = &field.metadata.default
            {
                return Err(Error::new(
                    default.span,
                    "a tuple payload cannot declare default",
                ));
            }
            if matches!(style, Style::Tuple)
                && (field.metadata.skip.is_some() || field.metadata.choices.is_some())
            {
                return Err(Error::new(
                    field.ident.span(),
                    "a tuple payload cannot declare skip or choices",
                ));
            }
            if field.metadata.skip.is_some() {
                if let Some(expr) = field
                    .metadata
                    .default
                    .as_mut()
                    .and_then(|d| d.expression.as_mut())
                {
                    ReplaceSelf(name).visit_expr_mut(expr);
                }
                skipped.push(field);
                continue;
            }
            if let Some(first) = seen.insert(field.id.value(), field.id.span()) {
                let mut error = Error::new(field.id.span(), "duplicate persistent field ID");
                error.combine(Error::new(first, "first declared here"));
                return Err(error);
            }
            active.push(field);
        }
        Ok(Self {
            tag,
            style,
            fields: active,
            skipped,
        })
    }

    fn variant_name(&self) -> Option<String> {
        self.tag.as_ref().map(|(name, _)| name.unraw().to_string())
    }

    pub(super) fn constructor(
        &self,
        prefix: TokenStream2,
        access: impl Fn(usize, &PersistentField) -> TokenStream2,
        pattern: bool,
    ) -> TokenStream2 {
        let prefix = self
            .tag
            .as_ref()
            .map_or_else(|| prefix.clone(), |(name, _)| quote!(#prefix::#name));
        match self.style {
            Style::Unit => prefix,
            Style::Tuple => {
                let field = access(0, &self.fields[0]);
                quote!(#prefix(#field))
            }
            Style::Named => {
                let fields = self.fields.iter().enumerate().map(|(index, field)| {
                    let ident = &field.ident;
                    let value = access(index, field);
                    quote!(#ident: #value)
                });
                if pattern {
                    quote!(#prefix { #(#fields,)* .. })
                } else {
                    let skipped = self.skipped.iter().map(|field| {
                        let ident = &field.ident;
                        let value =
                            metadata::rust_default(field.metadata.default.as_deref(), &field.ty);
                        quote!(#ident: #value)
                    });
                    quote!(#prefix { #(#fields,)* #(#skipped,)* })
                }
            }
        }
    }

    pub(super) fn shape(&self, support: &TokenStream2) -> TokenStream2 {
        let payload = match self.style {
            Style::Unit => quote!(::core::option::Option::None),
            Style::Tuple => {
                let shape = field_shape(&self.fields[0], support);
                quote!(::core::option::Option::Some(#shape))
            }
            Style::Named => {
                let members = self.fields.iter().map(|field| {
                    let id = &field.id;
                    let shape_fn = field_shape_fn(field, support);
                    let default = field_default(field, support, None);
                    let choices = field.metadata.choices.as_deref().unwrap_or_default();
                    quote!(#support::MemberDescriptor {
                        id: #id,
                        shape: #shape_fn,
                        default: || ::core::result::Result::Ok(#default),
                        choices: &[#(#choices),*],
                    })
                });
                let record = quote!(#support::record_shape(&[#(#members),*]));
                if self.tag.is_none() {
                    return record;
                }
                quote!(::core::option::Option::Some(#record?))
            }
        };
        let name = self.variant_name();
        let discriminant = self.tag.as_ref().map(|(_, value)| value);
        quote!(#support::ComponentEnumVariant { name: ::core::convert::Into::into(#name), discriminant: #discriminant, payload: #payload })
    }

    pub(super) fn bind(ident: &Ident) -> Ident {
        format_ident!("__schema_{}", ident.unraw(), span = Span::mixed_site())
    }

    pub(super) fn pattern(&self, prefix: TokenStream2) -> TokenStream2 {
        self.constructor(
            prefix,
            |_, field| {
                let ident = Self::bind(&field.ident);
                quote!(#ident)
            },
            true,
        )
    }

    pub(super) fn encode(&self, support: &TokenStream2) -> TokenStream2 {
        let pattern = self.pattern(quote!(Self));
        let payload = match self.style {
            Style::Unit => quote!(#support::ComponentValue::Null),
            Style::Tuple => {
                let binding = Self::bind(&self.fields[0].ident);
                quote!(#support::encode_persistent_field(#binding)?)
            }
            Style::Named if self.fields.is_empty() => {
                quote!(#support::ComponentValue::Map(::std::collections::BTreeMap::new()))
            }
            Style::Named => {
                let entries = self.fields.iter().map(|field| {
                    let id = &field.id;
                    let binding = Self::bind(&field.ident);
                    quote!((#id, #support::encode_persistent_field(#binding)?))
                });
                quote!(#support::ComponentValue::map([#(#entries),*]))
            }
        };
        let result = self.variant_name().map_or(
            payload.clone(),
            |name| quote!(#support::ComponentValue::map([(#name, #payload)])),
        );
        quote!(#pattern => #result)
    }

    pub(super) fn prepare_update(
        &self,
        refutable: bool,
        support: &TokenStream2,
    ) -> Option<TokenStream2> {
        if self.fields.is_empty() {
            return None;
        }
        let write_child = |field: &PersistentField| {
            let ty = &field.ty;
            let id = &field.id;
            // A write binds only its destination. Emitting every sibling here made
            // the generated match quadratic in the number of record members.
            let variant = self.tag.as_ref().map(|(tag, _)| quote!(::#tag));
            let pattern = if matches!(self.style, Style::Tuple) {
                quote!(Self #variant (child))
            } else {
                let ident = &field.ident;
                quote!(Self #variant { #ident: child, .. })
            };
            let select = if matches!(self.style, Style::Tuple) {
                quote!(let child_value = payload;)
            } else {
                quote! {
                    let child_value = payload.get(#id)
                        .ok_or_else(|| #support::ComponentCodecError::missing_field(#id))?;
                }
            };
            let bind = if refutable {
                quote!(let #pattern = target else { ::core::unreachable!("prepared enum variant") };)
            } else {
                quote!(let #pattern = target;)
            };
            quote! {
                #select
                let update = <#ty as #support::SchemaValue>::prepare_update_path(child_value, rest, #id)?;
                return ::core::result::Result::Ok(::std::boxed::Box::new(move |target| {
                    #bind
                    update(child);
                }));
            }
        };
        let update = if matches!(self.style, Style::Tuple) {
            let write = write_child(&self.fields[0]);
            quote!(let rest = path; #write)
        } else {
            let writes = self.fields.iter().map(|field| {
                let id = &field.id;
                let write = write_child(field);
                quote!(#id => { #write })
            });
            quote! {
                if let [#support::ComponentFieldPathSegment::Field(name), rest @ ..] = path {
                    match name.as_str() { #(#writes,)* _ => {} }
                }
            }
        };
        Some(match self.variant_name() {
            Some(name) => quote! {
                #name => {
                    let payload = value.get(#name)
                        .ok_or_else(|| #support::ComponentCodecError::missing_field(#name))?;
                    #update
                }
            },
            None => quote!(let path = _path; let payload = value; #update),
        })
    }

    pub(super) fn decode(&self, support: &TokenStream2) -> TokenStream2 {
        let result = self.constructor(
            quote!(Self),
            |index, field| {
                let ty = &field.ty;
                let id = &field.id;
                if matches!(self.style, Style::Tuple) {
                    quote!(<#ty as #support::SchemaValue>::decode(value, #id)?)
                } else {
                    quote!(#support::decode_record_member::<#ty>(value, &members[#index])?)
                }
            },
            false,
        );
        let members = (matches!(self.style, Style::Named) && !self.fields.is_empty()).then(|| quote! {
            let ::core::option::Option::Some(#support::ComponentValueShape::Record { members }) = _shape else { ::core::unreachable!() };
        });
        let body = quote!({ #members ::core::result::Result::Ok(#result) });
        self.variant_name()
            .map_or(body.clone(), |name| quote!(#name => #body))
    }

    pub(super) fn decode_record(&self, support: &TokenStream2) -> TokenStream2 {
        let ids = self.fields.iter().map(|field| &field.id);
        let result = self.constructor(
            quote!(Self),
            |index, field| {
                let ty = &field.ty;
                quote!(#support::decode_record_cell::<#ty>(cells[#index], &members[#index])?)
            },
            false,
        );
        let members = (!self.fields.is_empty()).then(|| quote!(let members = schema.members();));
        quote! {
            fn decode_record<'a>(
                schema: &#support::ComponentRecordSchema,
                cell: impl ::core::ops::Fn(::core::primitive::usize) -> ::core::option::Option<#support::ComponentValueRef<'a>>,
                field: &::core::primitive::str,
            ) -> ::core::result::Result<Self, #support::ComponentCodecError> {
                let cells = schema.read_validated_cells(field, &[#(#ids),*], cell)?;
                #members
                ::core::result::Result::Ok(#result)
            }
        }
    }
}
