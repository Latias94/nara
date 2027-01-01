use std::path::Path;

use nara_reflect::{
    ComponentFieldPathSegment as Segment, ComponentNumericBound as Bound, ComponentNumericDomain,
    ComponentNumericInterval as Interval, ComponentSchema, ComponentSchemaCatalog, ComponentTypeId,
    ComponentValue as Value, ComponentValueKind as Kind, ComponentValueShape as Shape, Schema,
};
use nara_scene::authoring::{SceneComponent, SceneDocument, SceneEntity, TilemapSource};
use serde::Serialize;

use nara_cook::schema::scene_schema_refs;

use super::{
    Diagnostic, INSPECT_SCHEMA_VERSION, InspectError, cached_schema, diagnostics_ok,
    read_manifest_config, scene::schema_expansion_error,
};

const DOCUMENT: &str = "00000000-0000-4000-8000-000000000001";
const ENTITY: &str = "00000000-0000-4000-8000-000000000002";
const ASSET: &str = "00000000-0000-4000-8000-000000000003";

#[derive(Debug, Serialize)]
pub struct SchemaExampleInspection {
    pub schema_version: u32,
    pub ok: bool,
    pub schema: ComponentSchema,
    /// An importable one-entity scene using the canonical authoring codec. Reference UUIDs in
    /// generated examples are placeholders for real project assets and entities.
    pub example_ron: Option<String>,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Serialize)]
pub struct SchemaListInspection {
    pub schema_version: u32,
    pub components: Vec<ComponentTypeId>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Lists the stable IDs available for schema inspection without executing the project.
pub fn inspect_schema_list(
    project_dir: &Path,
    prefix: Option<&str>,
) -> Result<SchemaListInspection, InspectError> {
    read_manifest_config(project_dir).map_err(|error| Diagnostic::from(&error))?;
    let mut diagnostics = Vec::new();
    let cached = cached_schema(project_dir, &mut diagnostics).unwrap_or_default();
    let components =
        inspection_schemas(&cached).map_err(|error| error.with_context(diagnostics.clone()))?;
    let components = components
        .into_iter()
        .map(ComponentSchema::id)
        .filter(|id| prefix.is_none_or(|prefix| id.as_str().starts_with(prefix)))
        .cloned()
        .collect();
    Ok(SchemaListInspection {
        schema_version: INSPECT_SCHEMA_VERSION,
        components,
        diagnostics,
    })
}

/// Reads a built-in or cached component schema by stable type ID and renders a scene example.
pub fn inspect_schema_example(
    project_dir: &Path,
    component_type: &str,
) -> Result<SchemaExampleInspection, InspectError> {
    let manifest = read_manifest_config(project_dir).map_err(|error| Diagnostic::from(&error))?;
    let mut diagnostics = Vec::new();
    let cached = cached_schema(project_dir, &mut diagnostics).unwrap_or_default();
    let schemas = match inspection_schemas(&cached) {
        Ok(schemas) => schemas,
        Err(error) => return Err(error.with_context(diagnostics)),
    };
    if !manifest.bitmasks.is_empty()
        && let Err(error) = schemas
            .iter()
            .try_for_each(|schema| manifest.validate_bitmasks(std::slice::from_ref(*schema)))
    {
        diagnostics.push(
            Diagnostic::error("nara.schema.bitmask_labels", "schema", error.to_string())
                .at_path("nara.toml"),
        );
    }
    let schema = schemas
        .into_iter()
        .find(|schema| schema.id().as_str() == component_type);
    let Some(schema) = schema else {
        let mut diagnostic = Diagnostic::error(
            "nara.inspect.schema_not_found",
            "schema",
            format!("no built-in or cached component type matches {component_type:?}"),
        );
        diagnostic.component_id = ComponentTypeId::try_new(component_type).ok();
        return Err(InspectError::from(diagnostic).with_context(diagnostics));
    };
    let example_ron = match render_example(schema) {
        Ok(ron) => Some(ron),
        Err(error) => {
            let mut diagnostic = Diagnostic::error("nara.inspect.schema_example", "schema", error);
            diagnostic.component_id = Some(schema.id().clone());
            diagnostics.push(diagnostic);
            None
        }
    };
    Ok(SchemaExampleInspection {
        schema_version: INSPECT_SCHEMA_VERSION,
        ok: diagnostics_ok(&diagnostics),
        schema: schema.clone(),
        example_ron,
        diagnostics,
    })
}

fn inspection_schemas(
    cached: &ComponentSchemaCatalog,
) -> Result<Vec<&ComponentSchema>, InspectError> {
    let mut schemas = scene_schema_refs(cached).map_err(schema_expansion_error)?;
    schemas.sort_unstable_by_key(|schema| schema.id());
    Ok(schemas)
}

fn render_example(schema: &ComponentSchema) -> Result<String, String> {
    if let Some(initial) = schema.authoring_initial_value() {
        return render_example_value(schema, initial.clone());
    }
    let primary = sample_component(schema, false)?;
    match render_example_value(schema, primary) {
        Ok(ron) => Ok(ron),
        Err(primary_err) => {
            // Components that enforce cross-field length invariants (e.g. `cells.len() == width * height`)
            // cannot validate when unconstrained integer counts default to 1 while collections are empty.
            let Ok(zero_int) = sample_component(schema, true) else {
                return Err(primary_err);
            };
            render_example_value(schema, zero_int).map_err(|_| primary_err)
        }
    }
}

fn render_example_value(schema: &ComponentSchema, value: Value) -> Result<String, String> {
    let value = schema
        .with_defaults(value)
        .map_err(|error| error.to_string())?;
    let mut entity = SceneEntity::new(
        ENTITY.parse().map_err(example_id_error)?,
        schema.id().as_str(),
    );
    entity.components.insert(
        schema.id().clone(),
        SceneComponent::known(schema.version(), value),
    );
    let mut document = SceneDocument::new(DOCUMENT.parse().map_err(example_id_error)?);
    document.entities.push(entity);
    document
        .to_ron_with(std::slice::from_ref(schema))
        .map_err(|error| error.to_string())
}

fn example_id_error(error: nara_core::UuidIdError) -> String {
    error.to_string()
}

#[test]
fn tilemap_example_does_not_supply_an_editor_add_component_template() {
    let schemas = nara_scene::authoring::builtin_component_schemas().unwrap();
    let schema = schemas
        .iter()
        .find(|schema| schema.id().as_str() == TilemapSource::COMPONENT_ID)
        .unwrap();
    assert!(schema.authoring_initial_value().is_none());
    let value = sample_component(schema, false).unwrap();
    let map = TilemapSource::decode_component((&value).into()).unwrap();
    assert_eq!((map.width, map.height), (1, 1));
    assert_eq!(map.cells.0, [0]);
    assert_eq!(map.tileset.source_id().to_string(), ASSET);
}

fn sample_component(schema: &ComponentSchema, zero_ints: bool) -> Result<Value, String> {
    // The grid dimensions and packed cells must agree. Only inspection may invent a tileset.
    if !zero_ints && schema.id().as_str() == TilemapSource::COMPONENT_ID {
        return TilemapSource {
            tileset: nara_asset::AssetProductRef::primary(ASSET.parse().map_err(example_id_error)?),
            tile_size: nara_core::Vec2::ONE,
            width: 1,
            height: 1,
            origin_x: 0,
            origin_y: 0,
            layer: 0,
            cells: vec![0].into(),
            projection: Default::default(),
        }
        .encode_component()
        .map_err(|error| error.to_string());
    }
    let mut fields: Vec<_> = schema.fields().iter().collect();
    fields.sort_unstable_by(|left, right| left.path().segments().cmp(right.path().segments()));
    let mut result = if fields.is_empty() {
        Value::Map(Default::default())
    } else {
        Value::Null
    };
    for field in fields {
        let value = field
            .default_value()
            .cloned()
            .or_else(|| sample(field.shape(), field.choices(), zero_ints));
        let Some(value) = value else {
            if field.is_required() {
                return Err(format!("no authoring example for field {}", field.path()));
            }
            continue;
        };
        if !insert(&mut result, field.path().segments(), value) {
            return Err(format!("cannot represent example field {}", field.path()));
        }
    }
    if result == Value::Null && !schema.fields().iter().any(|field| field.path().is_empty()) {
        result = Value::Map(Default::default());
    }
    Ok(result)
}

fn insert(root: &mut Value, path: &[Segment], value: Value) -> bool {
    let Some((segment, tail)) = path.split_first() else {
        *root = value;
        return true;
    };
    match segment {
        Segment::Field(name) => {
            if *root == Value::Null {
                *root = Value::Map(Default::default());
            }
            let Value::Map(fields) = root else {
                return false;
            };
            insert(
                fields.entry(name.clone()).or_insert(Value::Null),
                tail,
                value,
            )
        }
        Segment::Index(index) => {
            if *root == Value::Null {
                *root = Value::List(Vec::new());
            }
            let Value::List(items) = root else {
                return false;
            };
            let index = *index as usize;
            if index == items.len() {
                items.push(Value::Null);
            }
            items
                .get_mut(index)
                .is_some_and(|child| insert(child, tail, value))
        }
        Segment::Variant(_) | Segment::Key(_) => false,
    }
}

fn sample(shape: &Shape, choices: &[String], zero_ints: bool) -> Option<Value> {
    Some(match shape {
        Shape::Scalar {
            kind,
            numeric_interval: Some(interval),
            numeric_domain,
        } => {
            return number(*interval, *numeric_domain, shape).filter(|value| value.kind() == *kind);
        }
        Shape::Scalar { kind, .. } => match kind {
            Kind::Null => Value::Null,
            Kind::Bool => Value::Bool(false),
            Kind::I64 => Value::I64(if zero_ints { 0 } else { 1 }),
            Kind::U64 => Value::U64(if zero_ints { 0 } else { 1 }),
            Kind::F64 => Value::f64(1.0).ok()?,
            Kind::String => {
                Value::String(choices.first().cloned().unwrap_or_else(|| "example".into()))
            }
            Kind::PackedU16 => Value::PackedU16(Vec::new()),
            Kind::PackedU32 => Value::PackedU32(Vec::new()),
            Kind::PackedI32 => Value::PackedI32(Vec::new()),
            Kind::PackedF32 => Value::PackedF32(Vec::new()),
            Kind::Bytes => Value::Bytes(Vec::new()),
            _ => return None,
        },
        Shape::EntityRef => Value::EntityReference(ENTITY.parse().ok()?),
        Shape::AssetRef { .. } | Shape::AssetProductRef { .. } | Shape::StableAssetRef { .. } => {
            Value::AssetReference(ASSET.parse().ok()?)
        }
        Shape::Record { members } => Value::Map(
            members
                .iter()
                .map(|member| {
                    let value = member
                        .default_value
                        .clone()
                        .or_else(|| sample(&member.shape, &member.choices, zero_ints))?;
                    Some((member.name.clone(), value))
                })
                .collect::<Option<_>>()?,
        ),
        Shape::List { .. } | Shape::KeyedList { .. } | Shape::Set { .. } => Value::List(Vec::new()),
        Shape::Map { .. } | Shape::DynamicMap { .. } => Value::Map(Default::default()),
        Shape::Enum { variants } => {
            return variants.iter().find_map(|variant| {
                let payload = match &variant.payload {
                    Some(shape) => sample(shape, &[], zero_ints)?,
                    None => Value::Null,
                };
                Some(Value::map([(variant.name.as_str(), payload)]))
            });
        }
        Shape::Bitmask { .. } => Value::U64(0),
        Shape::Optional { .. } => Value::Null,
        Shape::Opaque { .. } => return None,
    })
}

fn number(
    interval: Interval,
    domain: Option<ComponentNumericDomain>,
    shape: &Shape,
) -> Option<Value> {
    match interval {
        Interval::I64 { min, max } => [
            Some(1),
            Some(0),
            min.and_then(|bound| match bound {
                Bound::Included(value) => Some(value),
                Bound::Excluded(value) => value.checked_add(1),
            }),
            max.and_then(|bound| match bound {
                Bound::Included(value) => Some(value),
                Bound::Excluded(value) => value.checked_sub(1),
            }),
        ]
        .into_iter()
        .flatten()
        .map(Value::I64)
        .find(|value| shape.accepts_value(value)),
        Interval::U64 { min, max } => [
            Some(1),
            Some(0),
            min.and_then(|bound| match bound {
                Bound::Included(value) => Some(value),
                Bound::Excluded(value) => value.checked_add(1),
            }),
            max.and_then(|bound| match bound {
                Bound::Included(value) => Some(value),
                Bound::Excluded(value) => value.checked_sub(1),
            }),
        ]
        .into_iter()
        .flatten()
        .map(Value::U64)
        .find(|value| shape.accepts_value(value)),
        Interval::F64 { min, max } => {
            let bound = |bound| match bound {
                Bound::Included(value) | Bound::Excluded(value) => {
                    nara_reflect::ComponentFloat::get(value)
                }
            };
            let min = min.map_or(0.0, bound);
            let max = max.map_or(0.0, bound);
            let inward = if domain == Some(ComponentNumericDomain::F32) {
                [
                    f64::from((min as f32).next_up()),
                    f64::from((max as f32).next_down()),
                ]
            } else {
                [min.next_up(), max.next_down()]
            };
            [1.0, 0.0, min, max, min.midpoint(max), inward[0], inward[1]]
                .into_iter()
                .filter_map(|candidate| Value::f64(candidate).ok())
                .find(|value| shape.accepts_value(value))
        }
    }
}
