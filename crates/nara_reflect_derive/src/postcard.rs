use super::*;

pub(super) fn postcard_defaults(support: &TokenStream2) -> TokenStream2 {
    quote! {
        fn encode_postcard(&self) -> ::core::result::Result<::std::vec::Vec<::core::primitive::u8>, #support::ComponentCodecError> {
            <Self as #support::Schema>::encode_postcard_with_limits(self, <#support::PostcardLimits as ::core::default::Default>::default())
        }
        fn decode_postcard(bytes: &[::core::primitive::u8]) -> ::core::result::Result<Self, #support::ComponentCodecError> {
            <Self as #support::Schema>::decode_postcard_with_limits(bytes, <#support::PostcardLimits as ::core::default::Default>::default())
        }
    }
}

pub(super) fn postcard_methods(
    fields: &[PersistentField],
    skipped_decoders: &[TokenStream2],
    component: &Ident,
    is_unit: bool,
    validator: Option<&Path>,
    support: &TokenStream2,
) -> TokenStream2 {
    let writes = fields.iter().map(|field| {
        let ident = &field.ident;
        let id = &field.id;
        quote!((#id, &self.#ident))
    });
    let reads = fields.iter().map(|field| {
        let ident = &field.ident;
        let ty = &field.ty;
        let id = &field.id;
        quote!(#ident: #support::read_postcard_field_with_budget::<#ty>(&mut bytes, #id, &mut budget)?)
    });
    let references = fields.iter().map(|field| {
        let ident = &field.ident;
        match field.asset_demand {
            Some((demand, _)) => {
                let demand = demand.tokens(support);
                quote!(#support::visit_postcard_field_references_with_demand(
                    &self.#ident,
                    ::core::option::Option::Some(#demand),
                    _visit,
                )?;)
            }
            None => quote!(#support::visit_postcard_field_references(&self.#ident, _visit)?;),
        }
    });
    let constructed = if is_unit {
        quote!(Self)
    } else {
        quote!(Self { #(#reads,)* #(#skipped_decoders,)* })
    };
    let write_checks = postcard_checks(fields, |ident| quote!(self.#ident), support);
    let read_checks = postcard_checks(fields, |ident| quote!(#component.#ident), support);
    // A validator can inspect skipped fields even inside nested SchemaValues.
    // Validate the same defaulted view as decoding without requiring Clone.
    let validate_write = validator.map(|_| {
        quote! {
            <Self as #support::Schema>::decode_postcard_with_limits(&bytes, _limits)?;
        }
    });
    let validate_read = validator.map(|validate| quote!(#validate(&#component)?;));
    let mutable = (!fields.is_empty()).then(|| quote!(mut));
    let defaults = postcard_defaults(support);
    let budget = (!fields.is_empty())
        .then(|| quote!(let mut budget = #support::PostcardElementBudget::with_limit(_limits.max_elements);));
    quote! {
        #support::__schema_postcard_methods! {
            #defaults
            fn encode_postcard_with_limits(&self, _limits: #support::PostcardLimits) -> ::core::result::Result<::std::vec::Vec<::core::primitive::u8>, #support::ComponentCodecError> {
                #write_checks
                let bytes = #support::encode_postcard_fields(&[#(#writes),*], _limits)?;
                #validate_write
                ::core::result::Result::Ok(bytes)
            }

            fn decode_postcard_with_limits(#mutable bytes: &[::core::primitive::u8], _limits: #support::PostcardLimits) -> ::core::result::Result<Self, #support::ComponentCodecError> {
                #budget
                let #component = #constructed;
                #support::finish_postcard(bytes)?;
                #read_checks
                #validate_read
                ::core::result::Result::Ok(#component)
            }

            fn visit_postcard_references(
                &self,
                _visit: &mut dyn ::core::ops::FnMut(#support::PostcardReference),
            ) -> ::core::result::Result<(), #support::ComponentCodecError> {
                #(#references)*
                ::core::result::Result::Ok(())
            }
        }
    }
}

pub(super) fn postcard_checks(
    fields: &[PersistentField],
    access: impl Fn(&Ident) -> TokenStream2,
    support: &TokenStream2,
) -> TokenStream2 {
    let checks = fields.iter().map(|field| {
        let id = &field.id;
        let value = access(&field.ident);
        let ty = &field.ty;
        let choices = field.metadata.choices.as_ref().map(|choices| quote! {
            #support::check_postcard_choice(&#value, #id, &[#(#choices),*])?;
        });
        let range = field.range.as_ref().map(|range| {
            let min = range.min.as_ref().map(|(inclusive, bound)| {
                let compare = if *inclusive { quote!(<) } else { quote!(<=) };
                quote! {
                    let minimum: #ty = #bound;
                    if #value #compare minimum {
                        return ::core::result::Result::Err(#support::ComponentCodecError::invalid_field(#id, "value in schema range"));
                    }
                }
            });
            let max = range.max.as_ref().map(|(inclusive, bound)| {
                let compare = if *inclusive { quote!(>) } else { quote!(>=) };
                quote! {
                    let maximum: #ty = #bound;
                    if #value #compare maximum {
                        return ::core::result::Result::Err(#support::ComponentCodecError::invalid_field(#id, "value in schema range"));
                    }
                }
            });
            quote!({ #min #max })
        });
        quote!(#choices #range)
    });
    quote!(#(#checks)*)
}
