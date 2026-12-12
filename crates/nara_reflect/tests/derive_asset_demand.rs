use std::collections::BTreeMap;

use nara_core::source::{AssetRef, AssetReferenceDemand};
use nara_ecs::Component;
use nara_reflect::{
    ComponentSchemaCatalog, ComponentValue, ComponentValueShape, Schema, validate_component_value,
};

type AssetAlias = AssetRef;
type OptionalAssets = Option<Vec<AssetAlias>>;
type AssetGroups = BTreeMap<String, Vec<Option<AssetAlias>>>;

trait ReferenceTypes {
    type Reference;
}

#[derive(Component, Schema, Debug, Clone, PartialEq)]
#[schema(
    id = "nara.test.AssetDemandProbe",
    version = 1,
    alias = "Asset demand probe",
    component_capabilities(scene, inspect, edit),
    field_capabilities(scene, inspect, edit, asset_ref)
)]
struct AssetDemandProbe {
    #[schema(id = "future", alias = "Future", asset_demand = deferred)]
    future: Option<Vec<AssetRef>>,
    #[schema(id = "alias", alias = "Alias", asset_demand = deferred)]
    aliased: OptionalAssets,
    #[schema(id = "groups", alias = "Groups", asset_demand = deferred)]
    groups: AssetGroups,
    #[schema(id = "associated", alias = "Associated", asset_demand = deferred)]
    associated: <Self as ReferenceTypes>::Reference,
    #[schema(id = "immediate", alias = "Immediate", asset_demand = immediate)]
    immediate: AssetRef,
    #[schema(id = "implicit", alias = "Implicit")]
    implicit: OptionalAssets,
}

impl ReferenceTypes for AssetDemandProbe {
    type Reference = AssetAlias;
}

#[test]
fn field_demand_overrides_recursive_shapes_including_aliases_and_associated_types() {
    use AssetReferenceDemand::{Deferred, Immediate};

    let schema = AssetDemandProbe::type_schema().unwrap();
    for (id, expected) in [
        (
            "future",
            ComponentValueShape::optional(ComponentValueShape::list(
                ComponentValueShape::AssetRef { demand: Deferred },
            )),
        ),
        (
            "alias",
            ComponentValueShape::optional(ComponentValueShape::list(
                ComponentValueShape::AssetRef { demand: Deferred },
            )),
        ),
        (
            "groups",
            ComponentValueShape::map(ComponentValueShape::list(ComponentValueShape::optional(
                ComponentValueShape::AssetRef { demand: Deferred },
            ))),
        ),
        (
            "associated",
            ComponentValueShape::AssetRef { demand: Deferred },
        ),
        (
            "immediate",
            ComponentValueShape::AssetRef { demand: Immediate },
        ),
        (
            "implicit",
            ComponentValueShape::optional(ComponentValueShape::list(
                ComponentValueShape::AssetRef { demand: Immediate },
            )),
        ),
    ] {
        let field = schema
            .fields()
            .iter()
            .find(|field| field.id().as_str() == id)
            .unwrap();
        assert_eq!(field.shape(), &expected, "field {id}");
    }
}

#[test]
fn asset_codecs_round_trip_nested_empty_and_absent_values() {
    let catalog =
        ComponentSchemaCatalog::from_components([AssetDemandProbe::type_schema().unwrap()])
            .unwrap();
    let schema = &catalog.components()[0];
    let shared = AssetRef::path("scenes/shared.scene").unwrap();
    let other = AssetRef::path("scenes/later.scene").unwrap();

    for (links, groups) in [
        (None, BTreeMap::new()),
        (
            Some(Vec::new()),
            BTreeMap::from([
                ("empty".to_owned(), Vec::new()),
                ("absent".to_owned(), vec![None]),
            ]),
        ),
        (
            Some(vec![shared.clone(), other.clone()]),
            BTreeMap::from([(
                "next".to_owned(),
                vec![Some(shared.clone()), None, Some(other.clone())],
            )]),
        ),
    ] {
        let expected = AssetDemandProbe {
            future: links.clone(),
            aliased: links,
            groups,
            associated: shared.clone(),
            immediate: shared.clone(),
            implicit: Some(vec![shared.clone()]),
        };
        let encoded = expected.encode_component().unwrap();
        validate_component_value(schema, &encoded).unwrap();
        assert_eq!(
            encoded.field("future").unwrap(),
            encoded.field("alias").unwrap()
        );
        match &expected.future {
            None => assert_eq!(encoded.field("future").unwrap(), &ComponentValue::Null),
            Some(links) if links.is_empty() => assert_eq!(
                encoded.field("future").unwrap(),
                &ComponentValue::List(Vec::new())
            ),
            Some(_) => {}
        }

        assert_eq!(
            AssetDemandProbe::decode_component((&encoded).into()).unwrap(),
            expected,
        );
    }
}

#[cfg(feature = "postcard")]
#[test]
fn postcard_reference_visitors_match_declared_and_overridden_demands() {
    use nara_core::AssetId;
    use nara_core::source::AssetProductRef;
    use nara_reflect::{PostcardReference, SchemaValue};

    #[derive(SchemaValue, Debug, Clone, PartialEq)]
    struct NestedLinks {
        #[schema(asset_demand = deferred)]
        deferred_inner: AssetId,
        immediate_inner: AssetProductRef,
    }

    #[derive(SchemaValue, Debug, Clone, PartialEq)]
    enum LinkChoice {
        #[schema(discriminant = 0)]
        Deferred {
            #[schema(asset_demand = deferred)]
            clip: AssetId,
        },
        #[schema(discriminant = 1)]
        Immediate(AssetId),
    }

    #[derive(Component, Schema, Debug, Clone, PartialEq)]
    #[schema(id = "nara.test.PostcardDemandProbe", version = 1)]
    struct PostcardDemandProbe {
        nested_natural: NestedLinks,
        #[schema(asset_demand = deferred)]
        nested_forced_deferred: NestedLinks,
        #[schema(asset_demand = immediate)]
        nested_forced_immediate: NestedLinks,
        choice: LinkChoice,
        #[schema(asset_demand = deferred)]
        dynamic_deferred: BTreeMap<String, ComponentValue>,
    }

    let id = |n: u128| AssetId::try_from_uuid(uuid::Uuid::from_u128(n)).unwrap();
    let product = |n: u128| AssetProductRef::primary(id(n));
    let probe = PostcardDemandProbe {
        nested_natural: NestedLinks {
            deferred_inner: id(1),
            immediate_inner: product(2),
        },
        nested_forced_deferred: NestedLinks {
            deferred_inner: id(3),
            immediate_inner: product(4),
        },
        nested_forced_immediate: NestedLinks {
            deferred_inner: id(5),
            immediate_inner: product(6),
        },
        choice: LinkChoice::Deferred { clip: id(7) },
        dynamic_deferred: BTreeMap::from([(
            "stream".to_owned(),
            ComponentValue::AssetReference(id(8)),
        )]),
    };

    let expected = vec![
        PostcardReference::deferred_asset(product(1)),
        PostcardReference::immediate_asset(product(2)),
        PostcardReference::deferred_asset(product(3)),
        PostcardReference::deferred_asset(product(4)),
        PostcardReference::immediate_asset(product(5)),
        PostcardReference::immediate_asset(product(6)),
        PostcardReference::deferred_asset(product(7)),
        PostcardReference::deferred_asset(product(8)),
    ];

    let mut native_refs = Vec::new();
    probe
        .visit_postcard_references(&mut |reference| native_refs.push(reference))
        .unwrap();
    assert_eq!(native_refs, expected);

    let schema = PostcardDemandProbe::type_schema().unwrap();
    let mut dynamic_refs = Vec::new();
    let encoded = schema
        .encode_postcard_value_with_references(&probe.encode_component().unwrap(), |reference| {
            dynamic_refs.push(reference)
        })
        .unwrap();
    assert_eq!(dynamic_refs, expected);
    assert_eq!(encoded, probe.encode_postcard().unwrap());
    assert_eq!(
        PostcardDemandProbe::decode_postcard(&encoded).unwrap(),
        probe
    );
}
