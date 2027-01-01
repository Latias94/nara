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
