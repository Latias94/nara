use super::*;
use syn::parse_quote;

#[test]
fn schema_forms_reject_ambiguous_shapes_and_generic_caches() {
    for (input, message) in [
        (
            parse_quote!(
                struct Data<T>(T);
            ),
            "non-generic",
        ),
        (
            parse_quote!(
                struct Data
                where
                    Self: Copy;
            ),
            "where clause",
        ),
        (
            parse_quote!(
                struct Data(i32);
            ),
            "named fields",
        ),
        (
            parse_quote!(
                #[schema(crate = "runtime", id = "A", version = 1, transparent)]
                struct Data(i32, i32);
            ),
            "single-field tuple",
        ),
        (
            parse_quote!(
                #[schema(crate = "runtime", id = "A", version = 0)]
                enum Data {}
            ),
            "non-zero",
        ),
        (
            parse_quote!(
                #[schema(
                    id = "A",
                    version = 1,
                    field_capabilities(edit),
                    component_capabilities(scene)
                )]
                struct Data;
            ),
            "exceeds component",
        ),
    ] {
        assert!(
            expand_schema(input)
                .unwrap_err()
                .to_string()
                .contains(message)
        );
    }
}

#[test]
fn schema_value_rejects_empty_enums_and_unrepresentable_payloads() {
    for (input, message) in [
        (
            parse_quote!(
                #[schema(crate = "runtime")]
                enum Value {}
            ),
            "at least one variant",
        ),
        (
            parse_quote!(
                #[schema(crate = "runtime")]
                enum Value {
                    #[schema(discriminant = 1)]
                    Bad(u8, u8),
                }
            ),
            "exactly one field",
        ),
        (
            parse_quote!(
                #[schema(crate = "runtime", bitmask(bits = 8))]
                struct Value;
            ),
            "single-field tuple",
        ),
        (
            parse_quote!(
                struct Value<const N: usize> {
                    data: [u8; N],
                }
            ),
            "non-generic",
        ),
    ] {
        assert!(
            values::expand_value(input)
                .unwrap_err()
                .to_string()
                .contains(message)
        );
    }
}

#[test]
fn generated_code_handles_raw_names_qualified_primitives_and_unit_components() {
    let unit = expand_schema(parse_quote!(
        #[schema(crate = "::engine", id = "game.Unit", version = 1)]
        struct Unit;
    ))
    .unwrap();
    assert!(
        unit.to_string()
            .contains(&quote!(::core::convert::AsRef::as_ref).to_string())
    );
    syn::parse2::<syn::File>(unit).unwrap();
    let value = values::expand_value(parse_quote!(
        #[schema(crate = "::engine")]
        enum Value {
            #[schema(discriminant = 1)]
            r#type { r#match: u32, value: u32 },
            #[schema(discriminant = 2)]
            Empty,
        }
    ))
    .unwrap();
    syn::parse2::<syn::File>(value.clone()).unwrap();
    let text = value.to_string();
    for fragment in [
        quote!(::engine::__macro_support),
        quote!(::core::primitive::str),
        quote!(::core::unreachable!),
        quote!(::core::iter::Iterator::next),
        quote!(::core::iter::Iterator::find),
        quote!("type"),
        quote!("match"),
        quote!(r#match: child, ..),
    ] {
        assert!(text.contains(&fragment.to_string()), "{fragment}");
    }
    assert_eq!(
        dependency_ident("type", Span::call_site())
            .unwrap()
            .to_string(),
        "r#type"
    );
    assert!(dependency_ident("not a crate", Span::call_site()).is_err());
}

#[test]
fn tuple_payload_rejects_record_only_attributes() {
    for attr in [quote!(default), quote!(default = 7), quote!(id = "other")] {
        let err = values::expand_value(parse_quote! {
            #[schema(crate = "runtime")]
            enum Value {
                #[schema(discriminant = 1)]
                Item(#[schema(#attr)] u32),
            }
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "a tuple payload cannot declare default or id"
        );
    }
}

#[test]
fn conditional_variants_and_newtypes_are_rejected_before_expansion() {
    for input in [
        parse_quote!(
            #[schema(crate = "reflect")]
            enum State {
                #[cfg(any())]
                #[schema(discriminant = 1)]
                Active,
            }
        ),
        parse_quote!(
            #[schema(crate = "reflect", bitmask(bits = 8))]
            struct Flags(#[cfg_attr(any(), doc = "x")] u8);
        ),
    ] {
        assert!(values::expand_value(input).is_err());
    }
}

#[test]
fn invalid_steps_are_macro_errors() {
    for step in [quote!(0), quote!(-0.1), quote!(1e400), quote!(1e40f32)] {
        let field = parse_quote!(#[schema(step=#step)] size:f32);
        assert!(parse_field(field, false, Some((&[], &[]))).is_err());
    }
}

#[test]
fn skipped_default_resolves_self_before_emitting_the_local_visitor() {
    let tokens = values::expand_value(parse_quote! {
        #[schema(crate = "runtime")]
        struct Value {
            number: u32,
            #[schema(skip, default = Self::init())]
            cache: u32,
        }
    })
    .unwrap();
    let text = tokens.to_string();
    assert!(text.contains(&quote!(Value::init()).to_string()));
    assert!(!text.contains(&quote!(Self::init()).to_string()));
}

#[test]
fn dependency_names_respect_edition_keywords_and_path_roots() {
    let ident = |name| dependency_ident(name, Span::call_site());
    assert_eq!(ident("gen").unwrap().to_string(), "r#gen");
    assert_eq!(ident("engine").unwrap(), "engine");
    for name in ["self", "super", "crate", "Self", "_", "a::b", " a "] {
        assert!(ident(name).is_err(), "{name}");
    }
}

#[test]
fn schema_crate_overrides_accept_only_module_paths() {
    for (path, valid) in [
        ("::r#gen::reflect", true),
        ("crate::api", true),
        ("api<T>", false),
        ("api::<T>::reflect", false),
    ] {
        let input: DeriveInput = parse_quote! {
            #[schema(crate = #path)]
            struct Value { number: u32 }
        };
        assert_eq!(parse_component_args(&input.attrs).is_ok(), valid, "{path}");
        assert_eq!(values::expand_value(input).is_ok(), valid, "{path}");
    }
}
