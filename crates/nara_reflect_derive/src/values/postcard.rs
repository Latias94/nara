use super::*;

pub(super) fn postcard_names(
    name: &Ident,
    types: &[&Type],
    support: &TokenStream2,
) -> impl Fn(&str) -> Ident + use<> {
    let mut reserved = BTreeSet::from([name.unraw().to_string()]);
    let mut pending = vec![support.clone(), quote!(#(#types)*)];
    while let Some(tokens) = pending.pop() {
        for token in tokens {
            match token {
                proc_macro2::TokenTree::Ident(id) => {
                    reserved.insert(id.unraw().to_string());
                }
                proc_macro2::TokenTree::Group(group) => pending.push(group.stream()),
                _ => {}
            }
        }
    }
    move |base: &str| {
        let mut candidate = base.to_owned();
        while reserved.contains(&candidate) {
            candidate.push('_');
        }
        Ident::new(&candidate, Span::mixed_site())
    }
}

pub(super) fn postcard_impl(
    name: &Ident,
    cases: &[Case],
    tagged: bool,
    types: &[&Type],
    support: &TokenStream2,
) -> TokenStream2 {
    let fresh = postcard_names(name, types, support);
    let visitor = fresh("__NaraReadValue");
    let seq = fresh("__NaraSeqAccess");
    let serializer_ty = fresh("__NaraSerializer");
    let deserializer_ty = fresh("__NaraDeserializer");
    let max_len = usize::from(tagged)
        + cases
            .iter()
            .map(|case| case.fields.len())
            .max()
            .unwrap_or_default();
    let writes = cases.iter().map(|case| {
        let pattern = case.pattern(quote!(Self));
        let checks = postcard_checks(&case.fields, |ident| {
            let binding = Case::bind(ident);
            quote!(*#binding)
        }, support);
        let length = usize::from(tagged) + case.fields.len();
        let tag = case.tag.as_ref().map(|(_, tag)| quote! {
            #support::postcard_serde::ser::SerializeTuple::serialize_element(&mut tuple, & #tag)?;
        });
        let extra_depth = usize::from(tagged && matches!(case.style, Style::Named));
        let fields = case.fields.iter().map(|field| {
            let binding = Case::bind(&field.ident);
            quote!(#support::postcard_serde::ser::SerializeTuple::serialize_element(&mut tuple, &#support::WriteField::new(#binding, _depth + 1 + #extra_depth, _budget))?;)
        });
        quote!(#pattern => {
            (|| -> ::core::result::Result<(), #support::ComponentCodecError> {
                #checks
                ::core::result::Result::Ok(())
            })().map_err(#support::postcard_serde::ser::Error::custom)?;
            let mut tuple = serializer.serialize_tuple(#length)?;
            #tag
            #(#fields)*
            #support::postcard_serde::ser::SerializeTuple::end(tuple)
        })
    });
    let reads = cases.iter().map(|case| {
        let extra_depth = usize::from(tagged && matches!(case.style, Style::Named));
        let fields = case.fields.iter().map(|field| {
            let binding = Case::bind(&field.ident);
            let ty = &field.ty;
            let id = &field.id;
            quote!(let #binding = #support::read_tuple_field::<#ty, _>(&mut source, self.0 + #extra_depth, self.1, #id)?;)
        });
        let checks = postcard_checks(&case.fields, |ident| {
            let binding = Case::bind(ident);
            quote!(#binding)
        }, support);
        let constructed = case.constructor(quote!(#name), |_, field| {
            let binding = Case::bind(&field.ident);
            quote!(#binding)
        }, false);
        let read = quote!({
            #(#fields)*
            (|| -> ::core::result::Result<(), #support::ComponentCodecError> {
                #checks
                ::core::result::Result::Ok(())
            })().map_err(#support::postcard_serde::de::Error::custom)?;
            ::core::result::Result::Ok(#constructed)
        });
        case.tag.as_ref().map_or(read.clone(), |(_, tag)| quote!(#tag => #read))
    });
    let read = if tagged {
        quote! {
            match #support::read_tuple_field::<::core::primitive::u16, _>(&mut source, self.0, self.1, "discriminant")? {
                #(#reads,)*
                tag => ::core::result::Result::Err(#support::postcard_serde::de::Error::custom(
                    ::core::format_args!("unknown schema enum discriminant {tag}")
                )),
            }
        }
    } else {
        quote!(#(#reads)*)
    };
    let references = cases.iter().map(|case| {
        let pattern = case.pattern(quote!(Self));
        let fields = case.fields.iter().map(|field| {
            let binding = Case::bind(&field.ident);
            match field.asset_demand {
                Some((demand, _)) => {
                    let demand = demand.tokens(support);
                    quote!(#support::visit_postcard_field_references_with_demand(
                        #binding,
                        ::core::option::Option::Some(#demand),
                        _visit,
                    )?;)
                }
                None => quote!(#support::visit_postcard_field_references(#binding, _visit)?;),
            }
        });
        quote!(#pattern => { #(#fields)* })
    });
    quote! {
        #support::__schema_postcard_methods! {
            impl #support::PostcardField for #name {
                const HAS_REFERENCES: ::core::primitive::bool = false #(|| <#types as #support::PostcardField>::HAS_REFERENCES)*;

                fn write<#serializer_ty: #support::postcard_serde::Serializer>(&self, serializer: #serializer_ty, _depth: ::core::primitive::usize, _budget: &mut #support::PostcardElementBudget) -> ::core::result::Result<#serializer_ty::Ok, #serializer_ty::Error> {

                    match self { #(#writes,)* }
                }

                fn read<'de, #deserializer_ty: #support::postcard_serde::Deserializer<'de>>(deserializer: #deserializer_ty, depth: ::core::primitive::usize, budget: &mut #support::PostcardElementBudget) -> ::core::result::Result<Self, #deserializer_ty::Error> {
                    struct #visitor<'a>(::core::primitive::usize, &'a mut #support::PostcardElementBudget);
                    impl<'de> #support::postcard_serde::de::Visitor<'de> for #visitor<'_> {
                        type Value = #name;

                        fn expecting(&self, formatter: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                            formatter.write_str("a schema Postcard tuple")
                        }

                        fn visit_seq<#seq: #support::postcard_serde::de::SeqAccess<'de>>(self, mut source: #seq) -> ::core::result::Result<Self::Value, #seq::Error> {
                            #read
                        }
                    }
                    deserializer.deserialize_tuple(#max_len, #visitor(depth + 1, budget))
                }

                fn visit_references(
                    &self,
                    _visit: &mut dyn ::core::ops::FnMut(#support::PostcardReference),
                ) -> ::core::result::Result<(), #support::ComponentCodecError> {
                    match self { #(#references,)* }
                    ::core::result::Result::Ok(())
                }
            }
        }
    }
}
