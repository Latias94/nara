use std::collections::BTreeSet;

use proc_macro2::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Error, Fields, LitStr, Result, ext::IdentExt};

pub(super) fn expand(input: DeriveInput) -> Result<TokenStream> {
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
            attribute.parse_nested_meta(|meta| {
                if meta.path.is_ident("parameters") && !uniform {
                    uniform = true;
                } else if meta.path.is_ident("id") && id.is_none() {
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
            if id.is_some() || parameter.replace((ident, &field.ty)).is_some() {
                return Err(Error::new_spanned(
                    ident,
                    "mark exactly one uniform field with #[material(parameters)]",
                ));
            }
        } else {
            let name = LitStr::new(&ident.unraw().to_string(), ident.span());
            let id = id.unwrap_or_else(|| name.clone());
            if id.value().trim().is_empty() || !ids.insert(id.value()) {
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
    let support = super::support_path(super::crate_override(&input.attrs)?)?;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    let declarations = textures
        .iter()
        .map(|(id, name)| quote!(#support::MaterialTextureField { id: #id, name: #name }));
    Ok(quote! {
        impl #impl_generics #support::MaterialBindings for #name #type_generics #where_clause {
            type Parameters = #parameter_type;
            const TEXTURES: &'static [#support::MaterialTextureField] = &[#(#declarations),*];

            fn parameters(&self) -> &Self::Parameters {
                &self.#parameter
            }

            fn textures(&self) -> ::std::vec::Vec<#support::TextureRef> {
                ::std::vec![#(::core::convert::Into::into(self.#texture_fields.clone())),*]
            }
        }
    })
}
