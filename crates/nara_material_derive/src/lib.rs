//! Derives stable material parameters together with their actual encase layout.
#![forbid(unsafe_code)]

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
#[proc_macro_derive(MaterialParameters, attributes(material, shader))]
pub fn derive_material_parameters(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand(input)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

// Keep these compile-time checks in sync with nara_render_frame::material.
const MAX_MATERIAL_PARAMETERS: usize = 32;

fn validate_semantic_id(id: &LitStr) -> Result<()> {
    let value = id.value();
    if value.trim().is_empty() {
        return Err(Error::new_spanned(
            id,
            "material semantic id must not be empty",
        ));
    }
    if value.len() > 128
        || !value.as_bytes()[0].is_ascii_alphanumeric()
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(Error::new_spanned(
            id,
            "material semantic id must start with an ASCII letter or digit and contain at most 128 ASCII letters, digits, dots, underscores or hyphens",
        ));
    }
    Ok(())
}

fn expand(input: DeriveInput) -> Result<TokenStream2> {
    if !input.generics.params.is_empty() {
        return Err(Error::new_spanned(
            &input.generics,
            "MaterialParameters does not support generic structs or where clauses",
        ));
    }
    if let Some(where_clause) = &input.generics.where_clause {
        return Err(Error::new_spanned(
            where_clause,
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
    if fields.len() > MAX_MATERIAL_PARAMETERS {
        return Err(Error::new_spanned(
            &fields[MAX_MATERIAL_PARAMETERS],
            format!("MaterialParameters supports at most {MAX_MATERIAL_PARAMETERS} fields"),
        ));
    }
    reject_shader_layout(&input.attrs)?;
    let explicit = crate_override(&input.attrs)?;
    let mut ids = BTreeSet::new();
    let mut declarations = Vec::new();
    let mut encoders = Vec::new();
    let mut decoders = Vec::new();
    let mut initializers = Vec::new();
    let mut field_data = Vec::new();
    for field in fields {
        let ident = field
            .ident
            .as_ref()
            .ok_or_else(|| Error::new(field.span(), "MaterialParameters requires named fields"))?;
        let mut id = None;
        reject_shader_layout(&field.attrs)?;
        for attribute in field
            .attrs
            .iter()
            .filter(|attr| attr.path().is_ident("material"))
        {
            parse_material(attribute, |meta| {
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
        validate_semantic_id(&id)?;
        if !ids.insert(id.value()) {
            return Err(Error::new_spanned(
                &id,
                "duplicate material semantic field id",
            ));
        }
        field_data.push((ident, &field.ty, id));
    }
    let support = support_path(explicit, input.ident.span())?;
    let field_count = field_data.len();
    let expected_ids = field_data.iter().map(|(_, _, id)| id);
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
                <::std::string::String as ::core::convert::From<&::core::primitive::str>>::from(#id),
                #support::material_parameter_value::<#ty>(#id, &self.#ident)?,
            );
        });
        // Layout validation accepts any u32 for bool. Defer that codec-only error
        // until all fields and unknown keys have passed the original layout checks.
        let decoded = quote::format_ident!("__nara_field_{index}", span = Span::mixed_site());
        decoders.push(quote! {
            let #decoded = match #support::material_parameter_from_values::<#ty>(#id, values) {
                ::core::result::Result::Err(error) if !::core::matches!(
                    error, #support::MaterialDeclarationError::InvalidBooleanParameter(_)
                ) => return ::core::result::Result::Err(error),
                result => result,
            };
        });
        initializers.push(quote!(#ident: #decoded?));
    }
    let shader_type = uniform_implementation(name, &support, &field_data)?;
    Ok(quote! {
        #shader_type

        #[automatically_derived]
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
                let mut values = #support::MaterialParameterValues::new();
                #(#encoders)*
                ::core::result::Result::Ok(values)
            }

            fn from_parameter_values(
                values: &#support::MaterialParameterValues,
            ) -> ::core::result::Result<Self, #support::MaterialDeclarationError> {
                #(#decoders)*
                if values.len() != #field_count {
                    const EXPECTED_IDS: &[&::core::primitive::str] = &[#(#expected_ids),*];
                    for key in values.keys() {
                        if !EXPECTED_IDS.contains(&key.as_str()) {
                            return ::core::result::Result::Err(
                                #support::MaterialDeclarationError::UnknownParameter(
                                    ::core::clone::Clone::clone(key)
                                )
                            );
                        }
                    }
                }
                ::core::result::Result::Ok(Self { #(#initializers),* })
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
        #[allow(non_snake_case)]
        struct #uniform { #(#declarations,)* }
    };
    let input = encase_syn::parse2(declaration.clone()).map_err(convert_error)?;
    let root = encase_syn::parse2(encase.clone()).map_err(convert_error)?;
    let mut generated: syn::File =
        syn::parse2(encase_derive_impl::derive_shader_type(input, &root))?;
    // Semantic reconstruction owns reads. Encase's reader can also collide with a field name.
    generated.items.retain_mut(|item| {
        if let syn::Item::Impl(implementation) = item {
            if implementation
                .trait_
                .as_ref()
                .and_then(|(_, path, _)| path.segments.last())
                .is_some_and(|segment| segment.ident == "CreateFrom" || segment.ident == "ReadFrom")
            {
                return false;
            }
            implementation
                .attrs
                .push(parse_quote!(#[automatically_derived]));
        }
        true
    });

    Ok(quote! {
        const _: () = {
            #declaration
            #generated

            #[automatically_derived]
            impl #encase::ShaderType for #name {
                type ExtraMetadata = #encase::private::StructMetadata<#field_count>;
                const METADATA: #encase::private::Metadata<Self::ExtraMetadata> =
                    <#uniform as #encase::ShaderType>::METADATA;
                const UNIFORM_COMPAT_ASSERT: fn() =
                    <#uniform as #encase::ShaderType>::UNIFORM_COMPAT_ASSERT;
            }

            #[automatically_derived]
            impl #encase::ShaderSize for #name {}

            #[automatically_derived]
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

fn reject_shader_layout(attributes: &[syn::Attribute]) -> Result<()> {
    if let Some(attribute) = attributes
        .iter()
        .find(|attr| attr.path().is_ident("shader"))
    {
        return Err(Error::new_spanned(
            attribute,
            "MaterialParameters does not support custom shader layout attributes",
        ));
    }
    Ok(())
}

fn parse_material(
    attribute: &syn::Attribute,
    mut parse: impl FnMut(syn::meta::ParseNestedMeta<'_>) -> Result<()>,
) -> Result<()> {
    let mut saw_any = false;
    attribute.parse_nested_meta(|meta| {
        saw_any = true;
        parse(meta)
    })?;
    if !saw_any {
        return Err(Error::new_spanned(
            attribute,
            "expected at least one argument inside #[material(...)]",
        ));
    }
    Ok(())
}

fn crate_override(attributes: &[syn::Attribute]) -> Result<Option<Path>> {
    let mut explicit = None;
    for attribute in attributes
        .iter()
        .filter(|attr| attr.path().is_ident("material"))
    {
        parse_material(attribute, |meta| {
            if !meta.path.is_ident("crate") {
                return Err(meta.error("expected #[material(crate = \"path\")] on the struct"));
            }
            if explicit.is_some() {
                return Err(meta.error("duplicate material crate override"));
            }
            let value = meta.value()?;
            explicit = Some(if value.peek(LitStr) {
                value.parse::<LitStr>()?.parse_with(Path::parse_mod_style)?
            } else {
                value.call(Path::parse_mod_style)?
            });
            Ok(())
        })?;
    }
    Ok(explicit)
}

fn support_path(explicit: Option<Path>, span: Span) -> Result<Path> {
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
                let dependency = crate_ident(package, span)?;
                parse_quote!(::#dependency)
            }
            Ok(FoundCrate::Name(name)) => {
                let dependency = crate_ident(&name, span)?;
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
        span,
        "material derives require a direct dependency on a Nara renderer or the nara facade; use #[material(crate = \"path\")] to override it",
    ))
}

fn crate_ident(name: &str, span: Span) -> Result<Ident> {
    use syn::{ext::IdentExt, parse::Parser};

    // syn 2 also accepts the Rust 2024 keyword gen as an ordinary identifier.
    if let Ok(mut ident) = syn::parse_str::<Ident>(name)
        && name != "gen"
        && !name.starts_with("r#")
        && ident == name
    {
        ident.set_span(span);
        return Ok(ident);
    }
    if !matches!(name, "self" | "super" | "crate" | "Self" | "_")
        && !name.starts_with("r#")
        && Ident::parse_any
            .parse_str(name)
            .is_ok_and(|ident| ident == name)
    {
        return Ok(Ident::new_raw(name, span));
    }
    Err(Error::new(
        span,
        format!("invalid dependency name {name:?}"),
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
    fn empty_material_lists_are_rejected_per_attribute_in_both_derives() {
        let diagnostic = "expected at least one argument inside #[material(...)]";
        let inputs: [DeriveInput; 2] = [
            parse_quote! {
                #[material(crate = engine)] #[material()]
                struct P { value: f32 }
            },
            parse_quote! {
                #[material(crate = engine)]
                struct P { #[material(id = "gain")] #[material()] value: f32 }
            },
        ];
        for input in inputs {
            assert_eq!(error(input.clone()), diagnostic);
            assert_eq!(bindings::expand(input).unwrap_err().to_string(), diagnostic);
        }
    }

    #[test]
    fn rejects_container_and_field_shader_layouts() {
        for input in [
            parse_quote! { #[shader(size(16))] struct P { value: f32 } },
            parse_quote! { struct P { #[shader(size(16))] value: f32 } },
        ] {
            assert!(error(input).contains("does not support custom shader layout"));
        }
    }

    #[test]
    fn consumer_derives_mark_every_impl_and_only_build_layout_on_request() {
        use syn::visit::Visit;

        struct CheckImpls;
        impl<'ast> Visit<'ast> for CheckImpls {
            fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
                assert!(
                    item.attrs
                        .iter()
                        .any(|attr| attr.path().is_ident("automatically_derived"))
                );
                syn::visit::visit_item_impl(self, item);
            }
        }

        let params_input: DeriveInput = parse_quote! {
            #[derive(Debug, PartialEq, MaterialParameters)]
            #[material(crate = ::nara_render_frame::material)]
            struct Params {
                enabled: bool,
                #[material(id = "surface.gain")]
                gain: f32,
            }
        };
        let bindings_input: DeriveInput = parse_quote! {
            #[derive(MaterialBindings)]
            #[material(crate = ::nara_render_frame::material)]
            struct Bindings {
                #[material(parameters)]
                params: Params,
            }
        };
        let expanded_params = expand(params_input).unwrap();
        let tokens = expanded_params.to_string();
        assert_eq!(tokens.matches("parameter_layout").count(), 1);
        assert!(!tokens.contains("validate_values"));
        CheckImpls.visit_file(&syn::parse2(expanded_params).unwrap());
        let expanded_bindings = bindings::expand(bindings_input).unwrap();
        CheckImpls.visit_file(&syn::parse2(expanded_bindings).unwrap());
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

    #[test]
    fn checks_runtime_id_grammar_and_uniform_limits() {
        for id in [
            "_leading",
            "bad id!",
            ".first",
            "a+b",
            "é",
            &"a".repeat(129),
        ] {
            assert!(
                error(parse_quote!(
                    struct P {
                        #[material(id = #id)]
                        tint: f32,
                    }
                ))
                .contains("semantic id")
            );
        }
        assert!(
            error(parse_quote!(
                struct P {
                    _tint: f32,
                }
            ))
            .contains("semantic id")
        );
        let id = "a".repeat(128);
        let uniform = |count| {
            let fields = (1..count).map(|i| quote::format_ident!("value{i}"));
            parse_quote! {
                #[material(crate = engine)] struct P {
                    #[material(id = #id)] _tint: f32, #(#fields: f32,)*
                }
            }
        };
        expand(uniform(32)).unwrap();
        assert!(error(uniform(33)).contains("32"));
    }

    #[test]
    fn generated_uniform_preserves_shader_spelling_without_reader_impls() {
        let tokens = expand(parse_quote! {
            #[material(crate = engine)] struct P { baseColor: f32, r#type: f32 }
        })
        .unwrap()
        .to_string();
        assert!(tokens.contains("# [allow (non_snake_case)] struct __NaraUniform"));
        assert!(tokens.contains("baseColor :") && tokens.contains("r#type :"));
        assert!(tokens.contains("WriteInto") && tokens.contains("ShaderSize"));
        assert!(!tokens.contains("ReadFrom") && !tokens.contains("CreateFrom"));
        assert!(tokens.contains(":: core :: convert :: From"));
    }

    #[test]
    fn parameter_ids_use_primitive_str_even_with_a_local_alias() {
        let expanded = expand(parse_quote! {
            #[material(crate = engine)] struct P { value: str }
        })
        .unwrap();
        let module: syn::File = syn::parse2(quote! { type str = u32; #expanded }).unwrap();
        let conversion = quote!(::core::convert::From<&::core::primitive::str>);
        assert!(
            quote!(#module)
                .to_string()
                .contains(&conversion.to_string())
        );
    }

    #[test]
    fn rejects_non_module_overrides() {
        for path in [
            quote!("engine<u32>"),
            quote!(engine<u32>),
            quote!(""),
            quote!("::"),
            quote!(engine::),
            quote!("a b"),
        ] {
            assert!(crate_override(&[parse_quote!(#[material(crate = #path)])]).is_err());
        }
    }

    #[test]
    fn cargo_dependency_names_are_single_safe_identifiers() {
        for (name, expected) in [
            ("renderer", "renderer"),
            ("type", "r#type"),
            ("match", "r#match"),
            ("gen", "r#gen"),
        ] {
            assert_eq!(
                super::crate_ident(name, Span::mixed_site())
                    .unwrap()
                    .to_string(),
                expected
            );
        }
        for name in [
            "self",
            "super",
            "crate",
            "Self",
            "_",
            "",
            "bad-name",
            "1st",
            "two names",
            "type ",
        ] {
            assert!(
                super::crate_ident(name, Span::mixed_site()).is_err(),
                "{name}"
            );
        }
    }
}
