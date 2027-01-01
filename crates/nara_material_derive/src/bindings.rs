use std::collections::BTreeSet;

use proc_macro2::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Error, Fields, LitStr, Result, ext::IdentExt};

pub(super) fn expand(input: DeriveInput) -> Result<TokenStream> {
    let explicit = super::crate_override(&input.attrs)?;
    let name = &input.ident;
    let Data::Struct(data) = &input.data else {
        return Err(Error::new_spanned(
            name,
            "MaterialBindings requires a named struct",
        ));
    };
    let Fields::Named(fields) = &data.fields else {
        return Err(Error::new_spanned(
            name,
            "MaterialBindings requires named fields",
        ));
    };
    let mut parameter = None;
    let mut ids = BTreeSet::new();
    let mut textures = Vec::new();
    let mut texture_fields = Vec::new();
    for field in &fields.named {
        let ident = field.ident.as_ref().expect("named field");
        let mut id = None;
        let mut uniform = false;
        for attribute in field
            .attrs
            .iter()
            .filter(|attr| attr.path().is_ident("material"))
        {
            super::parse_material(attribute, |meta| {
                if meta.path.is_ident("parameters") {
                    if uniform {
                        return Err(meta.error("duplicate parameters flag"));
                    }
                    if !meta.input.is_empty() && !meta.input.peek(syn::Token![,]) {
                        return Err(meta.error("parameters is a flag without arguments"));
                    }
                    uniform = true;
                } else if meta.path.is_ident("id") {
                    if id.is_some() {
                        return Err(meta.error("duplicate material texture id"));
                    }
                    id = Some(meta.value()?.parse::<LitStr>()?);
                } else {
                    return Err(
                        meta.error("expected a single material `parameters` or `id` attribute")
                    );
                }
                Ok(())
            })?;
        }
        if uniform {
            if let Some(id) = id {
                return Err(Error::new_spanned(
                    id,
                    "cannot combine parameters and id on the same field",
                ));
            }
            if parameter.replace((ident, &field.ty)).is_some() {
                return Err(Error::new_spanned(
                    ident,
                    "mark exactly one uniform field with #[material(parameters)]",
                ));
            }
        } else {
            let name = LitStr::new(&ident.unraw().to_string(), ident.span());
            let id = id.unwrap_or_else(|| name.clone());
            super::validate_semantic_id(&id)?;
            if !ids.insert(id.value()) {
                return Err(Error::new_spanned(
                    id,
                    "material texture IDs must be nonempty and unique",
                ));
            }
            textures.push((id, name));
            texture_fields.push(ident);
        }
    }
    let (parameter, parameter_type) = parameter.ok_or_else(|| {
        Error::new_spanned(name, "mark a uniform field with #[material(parameters)]")
    })?;
    let support = super::support_path(explicit, input.ident.span())?;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    let declarations = textures
        .iter()
        .map(|(id, name)| quote!(#support::MaterialTextureField { id: #id, name: #name }));
    Ok(quote! {
        #[automatically_derived]
        impl #impl_generics #support::MaterialBindings for #name #type_generics #where_clause {
            type Parameters = #parameter_type;
            const TEXTURES: &'static [#support::MaterialTextureField] = &[#(#declarations),*];

            fn parameters(&self) -> &Self::Parameters {
                &self.#parameter
            }

            fn textures(&self) -> ::std::vec::Vec<#support::TextureRef> {
                ::std::vec![#(::core::convert::Into::<#support::TextureRef>::into(::core::clone::Clone::clone(&self.#texture_fields))),*]
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    fn rejects(input: DeriveInput, diagnostic: &str) {
        let err = expand(input).unwrap_err().to_string();
        assert!(err.contains(diagnostic), "{err}");
    }

    #[test]
    fn validates_container_before_fields_and_requires_one_uniform() {
        rejects(
            parse_quote!(
                #[material(unknown)]
                struct Bad {}
            ),
            "on the struct",
        );
        rejects(
            parse_quote!(
                enum Bad {}
            ),
            "named struct",
        );
        rejects(
            parse_quote!(
                struct Bad(u32);
            ),
            "named fields",
        );
        rejects(
            parse_quote!(
                struct Bad {
                    texture: TextureRef,
                }
            ),
            "mark a uniform",
        );
        rejects(
            parse_quote!(
                struct Bad {
                    #[material(parameters)]
                    first: A,
                    #[material(parameters)]
                    second: B,
                }
            ),
            "exactly one",
        );
    }

    #[test]
    fn diagnoses_malformed_repeated_and_conflicting_field_attributes() {
        for (attrs, diagnostic) in [
            (quote!(#[material(other)]), "expected"),
            (quote!(#[material(parameters = true)]), "flag"),
            (quote!(#[material(parameters())]), "flag"),
            (quote!(#[material(parameters, parameters)]), "duplicate"),
            (
                quote!(#[material(parameters)] #[material(parameters)]),
                "duplicate",
            ),
            (quote!(#[material(id = "a", id = "b")]), "duplicate"),
            (quote!(#[material(parameters, id = "a")]), "cannot combine"),
            (
                quote!(#[material(id = "a")] #[material(parameters)]),
                "cannot combine",
            ),
        ] {
            rejects(parse_quote!(struct Bad { #attrs value: T }), diagnostic);
        }
    }

    #[test]
    fn rejects_duplicate_and_invalid_texture_ids_including_defaults() {
        rejects(
            parse_quote!(
                struct Bad {
                    first: T,
                    #[material(id = "first")]
                    second: T,
                }
            ),
            "unique",
        );
        rejects(
            parse_quote!(
                struct Bad {
                    _tint: T,
                }
            ),
            "semantic id",
        );
        for id in ["", " ", "_bad", "a/b", "bad id!", "é", &"a".repeat(129)] {
            rejects(
                parse_quote!(
                    struct Bad {
                        #[material(id = #id)]
                        field: T,
                    }
                ),
                "semantic id",
            );
        }
    }

    #[test]
    fn ordered_raw_textures_use_qualified_clone_and_explicit_facades() {
        for path in [quote!("::r#type::material"), quote!(::r#type::material)] {
            let expanded = expand(parse_quote! {
                #[material(crate = #path)]
                struct Bindings<T> where T: Clone {
                    r#type: T,
                    #[material(parameters,)] params: Uniform,
                    #[material(id = "2.mask-A_b")] _mask: T,
                }
            })
            .unwrap();
            syn::parse2::<syn::File>(expanded.clone()).unwrap();
            let tokens = expanded.to_string();
            assert!(tokens.contains(":: r#type :: material :: __macro_support"));
            assert!(tokens.contains(r#"id : "type" , name : "type""#));
            assert!(tokens.contains(r#"id : "2.mask-A_b" , name : "_mask""#));
            assert!(tokens.find("self . r#type").unwrap() < tokens.find("self . _mask").unwrap());
            assert_eq!(
                tokens.matches(":: core :: clone :: Clone :: clone").count(),
                2
            );
        }
    }
}
