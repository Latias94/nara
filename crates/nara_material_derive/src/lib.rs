//! Derives stable material parameters together with their actual encase layout.

use std::collections::BTreeSet;

use encase_derive_impl::syn as encase_syn;
use proc_macro::TokenStream;
use proc_macro_crate::{FoundCrate, crate_name};
use proc_macro2::{Ident, Span, TokenStream as TokenStream2};
use quote::quote;
use syn::ext::IdentExt;
use syn::spanned::Spanned;
use syn::{Data, DeriveInput, Error, Fields, LitStr, Path, Result, parse_macro_input, parse_quote};

mod bindings;

/// Assigns texture slots in field order and exposes the marked parameter uniform.
///
/// Mark one field `#[material(parameters)]` and use `TextureRef` for the remaining
/// fields. The field name is the WGSL variable name. Use `#[material(id = "stable-id")]`
/// to give a texture a semantic identity independent of its shader name.
#[proc_macro_derive(MaterialBindings, attributes(material))]
pub fn derive_material_bindings(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    bindings::expand(input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

/// Implements material values, reconstruction and encase's complete `ShaderType`.
///
/// The Rust field name is the shader member name and the default semantic ID.
/// `#[material(id = "stable-field-id")]` gives a field a separate semantic ID.
/// Supported types include `f32`, `i32`, `u32`, `glam::Vec2`, `Vec3`, and `Vec4`,
/// as well as Nara's `Color` (linear RGBA `vec4<f32>`) and `bool` (`u32` 0 or 1).
/// Rust type aliases work through the sealed field codec.
///
/// Renamed direct dependencies are detected in this order: `nara_render_frame`, `nara_render_core`,
/// `nara_render_3d`, `nara_render_2d`, then `nara`. To select an explicit material
/// module, use `#[material(crate = "engine::render_core::material")]`. The path
/// must expose material `__macro_support`. Unquoted paths are accepted too.
#[proc_macro_derive(MaterialParameters, attributes(material))]
pub fn derive_material_parameters(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand(input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn expand(input: DeriveInput) -> Result<TokenStream2> {
    if !input.generics.params.is_empty() || input.generics.where_clause.is_some() {
        return Err(Error::new_spanned(
            &input.generics,
            "MaterialParameters does not support generic structs or where clauses",
        ));
    }
    let fields = match &input.data {
        Data::Struct(data) => match &data.fields {
            Fields::Named(fields) if !fields.named.is_empty() => &fields.named,
            _ => {
                return Err(Error::new_spanned(
                    &input.ident,
                    "MaterialParameters requires a nonempty struct with named fields",
                ));
            }
        },
        _ => {
            return Err(Error::new_spanned(
                &input.ident,
                "MaterialParameters requires a struct with named fields",
            ));
        }
    };
    let explicit = crate_override(&input.attrs)?;
    let mut ids = BTreeSet::new();
    let mut declarations = Vec::new();
    let mut encoders = Vec::new();
    let mut decoders = Vec::new();
    let mut field_data = Vec::new();
    for field in fields {
        let ident = field
            .ident
            .as_ref()
            .ok_or_else(|| Error::new(field.span(), "MaterialParameters requires named fields"))?;
        let mut id = None;
        for attribute in &field.attrs {
            if attribute.path().is_ident("shader") {
                return Err(Error::new_spanned(
                    attribute,
                    "MaterialParameters does not support custom shader layout attributes",
                ));
            }
            if !attribute.path().is_ident("material") {
                continue;
            }
            attribute.parse_nested_meta(|meta| {
                if !meta.path.is_ident("id") {
                    return Err(meta.error("expected #[material(id = \"stable-field-id\")]"));
                }
                if id.is_some() {
                    return Err(meta.error("duplicate material field id attribute"));
                }
                id = Some(meta.value()?.parse::<LitStr>()?);
                Ok(())
            })?;
        }
        let id = id.unwrap_or_else(|| LitStr::new(&ident.unraw().to_string(), ident.span()));
        if id.value().trim().is_empty() {
            return Err(Error::new_spanned(
                &id,
                "material field id must not be empty",
            ));
        }
        if !ids.insert(id.value()) {
            return Err(Error::new_spanned(
                &id,
                "duplicate material semantic field id",
            ));
        }
        field_data.push((ident, &field.ty, id));
    }
    let support = support_path(explicit)?;
    let name = &input.ident;
    for (index, (ident, ty, id)) in field_data.iter().enumerate() {
        let shader_name = LitStr::new(&ident.unraw().to_string(), ident.span());
        declarations.push(quote! {
            #support::MaterialUniformField::new(
                #id,
                #shader_name,
                <#ty as #support::MaterialParameterField>::KIND,
                #support::material_uniform_offset(
                    <Self as #support::encase::ShaderType>::METADATA.offset(#index)
                )?,
            )?
        });
        encoders.push(quote! {
            values.insert(
                ::std::string::String::from(#id),
                #support::material_parameter_value::<#ty>(#id, &self.#ident)?,
            );
        });
        decoders.push(quote! {
            #ident: #support::material_parameter_from_values::<#ty>(#id, values)?
        });
    }
    let shader_type = uniform_implementation(name, &support, &field_data)?;
    Ok(quote! {
        #shader_type

        impl #support::MaterialParameters for #name {
            fn parameter_layout() -> ::core::result::Result<
                #support::MaterialParameterLayout,
                #support::MaterialDeclarationError,
            > {
                let byte_size = #support::material_uniform_size(
                    <Self as #support::encase::ShaderType>::min_size().get()
                )?;
                #support::MaterialParameterLayout::new(
                    ::std::vec![#(#declarations),*],
                    byte_size,
                )
            }

            fn parameter_values(&self) -> ::core::result::Result<
                #support::MaterialParameterValues,
                #support::MaterialDeclarationError,
            > {
                let layout = <Self as #support::MaterialParameters>::parameter_layout()?;
                let mut values = #support::MaterialParameterValues::new();
                #(#encoders)*
                layout.validate_values(&values)?;
                ::core::result::Result::Ok(values)
            }

            fn from_parameter_values(
                values: &#support::MaterialParameterValues,
            ) -> ::core::result::Result<Self, #support::MaterialDeclarationError> {
                let layout = <Self as #support::MaterialParameters>::parameter_layout()?;
                layout.validate_values(values)?;
                ::core::result::Result::Ok(Self { #(#decoders),* })
            }
        }
    })
}

/// Derives the GPU layout from the codecs' uniform types and forwards the writes through encase.
fn uniform_implementation(
    name: &Ident,
    support: &Path,
    fields: &[(&Ident, &syn::Type, LitStr)],
) -> Result<TokenStream2> {
    let convert_error = |error: encase_syn::Error| Error::new(error.span(), error);
    let types = fields.iter().map(|(_, ty, _)| ty);
    let mut reserved = BTreeSet::from([name.unraw().to_string()]);
    let mut pending = vec![quote!(#support), quote!(#(#types)*)];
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
    let fresh = |base: &str| {
        let mut candidate = base.to_owned();
        while reserved.contains(&candidate) {
            candidate.push('_');
        }
        Ident::new(&candidate, Span::mixed_site())
    };
    let uniform = fresh("__NaraUniform");
    let writer_ty = fresh("__NaraWriteTarget");
    let encase = quote!(#support::encase);
    let field_count = fields.len();
    let declarations = fields
        .iter()
        .map(|(field, ty, _)| quote!(#field: <#ty as #support::MaterialParameterField>::Uniform));
    let values = fields.iter().map(|(field, ty, _)| {
        quote!(#field: <#ty as #support::MaterialParameterField>::uniform(&self.#field))
    });
    let declaration = quote! {
        struct #uniform { #(#declarations,)* }
    };
    let input = encase_syn::parse2(declaration.clone()).map_err(convert_error)?;
    let root = encase_syn::parse2(encase.clone()).map_err(convert_error)?;
    let mut generated: syn::File =
        syn::parse2(encase_derive_impl::derive_shader_type(input, &root))?;
    // Semantic reconstruction owns reads. Encase's reader can also collide with a field name.
    generated.items.retain(|item| {
        !matches!(item, syn::Item::Impl(implementation)
            if implementation.trait_.as_ref().and_then(|(_, path, _)| path.segments.last())
                .is_some_and(|segment| segment.ident == "CreateFrom" || segment.ident == "ReadFrom"))
    });

    Ok(quote! {
        const _: () = {
            #declaration
            #generated

            impl #encase::ShaderType for #name {
                type ExtraMetadata = #encase::private::StructMetadata<#field_count>;
                const METADATA: #encase::private::Metadata<Self::ExtraMetadata> =
                    <#uniform as #encase::ShaderType>::METADATA;
                const UNIFORM_COMPAT_ASSERT: fn() =
                    <#uniform as #encase::ShaderType>::UNIFORM_COMPAT_ASSERT;
            }

            impl #encase::ShaderSize for #name {}

            impl #encase::internal::WriteInto for #name {
                fn write_into<#writer_ty: #encase::internal::BufferMut>(
                    &self,
                    writer: &mut #encase::internal::Writer<#writer_ty>,
                ) {
                    let uniform = #uniform { #(#values,)* };
                    #encase::internal::WriteInto::write_into(&uniform, writer);
                }
            }
        };
    })
}

fn crate_override(attributes: &[syn::Attribute]) -> Result<Option<Path>> {
    let mut explicit = None;
    for attribute in attributes
        .iter()
        .filter(|attr| attr.path().is_ident("material"))
    {
        attribute.parse_nested_meta(|meta| {
            if !meta.path.is_ident("crate") {
                return Err(meta.error("expected #[material(crate = \"path\")] on the struct"));
            }
            if explicit.is_some() {
                return Err(meta.error("duplicate material crate override"));
            }
            let value = meta.value()?;
            explicit = Some(if value.peek(LitStr) {
                value.parse::<LitStr>()?.parse::<Path>()?
            } else {
                value.parse::<Path>()?
            });
            Ok(())
        })?;
    }
    Ok(explicit)
}

fn support_path(explicit: Option<Path>) -> Result<Path> {
    if let Some(path) = explicit {
        return Ok(parse_quote!(#path::__macro_support));
    }
    let packages = [
        "nara_render_frame",
        "nara_render_core",
        "nara_render_3d",
        "nara_render_2d",
        "nara",
    ];
    for package in packages {
        let root: Path = match crate_name(package) {
            Ok(FoundCrate::Itself)
                if std::env::var("CARGO_CRATE_NAME").as_deref() == Ok(package) =>
            {
                parse_quote!(crate)
            }
            Ok(FoundCrate::Itself) => {
                let dependency = Ident::new(package, Span::call_site());
                parse_quote!(::#dependency)
            }
            Ok(FoundCrate::Name(name)) => {
                let dependency = Ident::new(&name, Span::call_site());
                parse_quote!(::#dependency)
            }
            Err(_) => continue,
        };
        return Ok(if package == "nara" {
            parse_quote!(#root::render_core::material::__macro_support)
        } else {
            parse_quote!(#root::material::__macro_support)
        });
    }
    Err(Error::new(
        Span::call_site(),
        "material derives require a direct dependency on a Nara renderer or the nara facade; use #[material(crate = \"path\")] to override it",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(input: DeriveInput) -> String {
        match expand(input) {
            Ok(_) => panic!("invalid material declaration was accepted"),
            Err(error) => error.to_string(),
        }
    }

    #[test]
    fn rejects_duplicate_or_empty_semantic_ids() {
        assert!(
            error(parse_quote! {
                struct Duplicate {
                    #[material(id = "value")]
                    first: f32,
                    value: f32,
                }
            })
            .contains("duplicate material semantic field id")
        );
        assert!(
            error(parse_quote! {
                struct Blank {
                    #[material(id = " \t")]
                    value: f32,
                }
            })
            .contains("must not be empty")
        );
    }

    #[test]
    fn rejects_shapes_before_invoking_encase() {
        for input in [
            parse_quote!(
                struct Empty {}
            ),
            parse_quote!(
                struct Unit;
            ),
            parse_quote!(
                struct Tuple(f32);
            ),
            parse_quote!(
                enum Choice {
                    One,
                }
            ),
            parse_quote!(union Bits { value: f32 }),
        ] {
            assert!(error(input).contains("named fields"));
        }
        assert!(
            error(parse_quote! {
                struct Generic<T> {
                    #[material(id = "value")]
                    value: T,
                }
            })
            .contains("does not support generic structs")
        );
        assert!(
            error(parse_quote! {
                struct Borrowed<'a> {
                    #[material(id = "value")]
                    value: &'a f32,
                }
            })
            .contains("does not support generic structs")
        );
    }

    #[test]
    fn rejects_misplaced_unknown_or_repeated_attributes() {
        for input in [
            parse_quote! {
                #[material(id = "container")]
                struct Container {
                    #[material(id = "value")]
                    value: f32,
                }
            },
            parse_quote! {
                #[material(crate = "first", crate = "second")]
                struct Container {
                    #[material(id = "value")]
                    value: f32,
                }
            },
            parse_quote! {
                struct Field {
                    #[material(id = "value", id = "other")]
                    value: f32,
                }
            },
            parse_quote! {
                struct Field {
                    #[material(id = "value", name = "renamed")]
                    value: f32,
                }
            },
            parse_quote! {
                struct Field {
                    #[material(id = "value")]
                    #[shader(size(runtime))]
                    value: f32,
                }
            },
        ] {
            assert!(!error(input).is_empty());
        }
    }

    #[test]
    fn explicit_facades_and_raw_identifiers_expand_as_rust_items() {
        for input in [
            parse_quote! {
                #[material(crate = "::renamed_engine::material")]
                struct Palette {
                    tint: Color,
                    enabled: bool,
                }
            },
            parse_quote! {
                #[material(crate = ::renamed_material)]
                struct RawIdentifier {
                    #[material(id = "stable.identity")]
                    r#type: f32,
                }
            },
        ] {
            let expanded = expand(input).expect("valid declaration expands");
            syn::parse2::<syn::File>(expanded).expect("derive emits complete Rust items");
        }
    }
}
