//! Borrowed storage and component-level evaluation shared by mounts, variants and reconcile.
use super::*;
use crate::authoring::{OverrideBaseline, prefab::PrefabVariant};

#[derive(Clone, Copy)]
pub(crate) struct SparseEditLayerRef<'a> {
    pub overrides: &'a BTreeMap<String, RawRon>,
    pub override_baselines: &'a BTreeMap<String, OverrideBaseline>,
    pub keyed_list_patches: &'a BTreeMap<String, RawKeyedListPatch>,
}

pub(crate) struct SparseEditLayerMut<'a> {
    pub overrides: &'a mut BTreeMap<String, RawRon>,
    pub override_baselines: &'a mut BTreeMap<String, OverrideBaseline>,
    pub keyed_list_patches: &'a mut BTreeMap<String, RawKeyedListPatch>,
}

macro_rules! layer_views {
    ($owner:ty) => {
        impl<'a> From<&'a $owner> for SparseEditLayerRef<'a> {
            fn from(layer: &'a $owner) -> Self {
                Self {
                    overrides: &layer.overrides,
                    override_baselines: &layer.override_baselines,
                    keyed_list_patches: &layer.keyed_list_patches,
                }
            }
        }
        impl<'a> From<&'a mut $owner> for SparseEditLayerMut<'a> {
            fn from(layer: &'a mut $owner) -> Self {
                Self {
                    overrides: &mut layer.overrides,
                    override_baselines: &mut layer.override_baselines,
                    keyed_list_patches: &mut layer.keyed_list_patches,
                }
            }
        }
    };
}
layer_views!(PrefabVariant);
layer_views!(PrefabInstance);

#[derive(Clone, Copy)]
pub(crate) enum RawEdit<'a> {
    Scalar(&'a RawRon),
    Patch(&'a RawKeyedListPatch),
}
#[derive(Default)]
pub(crate) struct ComponentEdits<'a> {
    overrides: Vec<Override<'a>>,
    patches: Vec<ListPatchEdit<'a>>,
}

pub(crate) type Groups<'a, T> = BTreeMap<(T, ComponentTypeId), ComponentEdits<'a>>;
impl<'a> SparseEditLayerRef<'a> {
    pub(crate) fn group<T: Ord, E>(
        self,
        mut route: impl FnMut(&'a str, RawEdit<'a>) -> Result<Option<(T, PrefabOverridePath)>, E>,
    ) -> Result<Groups<'a, T>, E> {
        let mut groups = Groups::new();
        let fields = self.overrides.iter().map(|(a, v)| (a, RawEdit::Scalar(v)));
        let patches = self
            .keyed_list_patches
            .iter()
            .map(|(a, v)| (a, RawEdit::Patch(v)));
        for (address, edit) in fields.chain(patches) {
            let Some((target, path)) = route(address, edit)? else {
                continue;
            };
            let group = groups
                .entry((target, path.component().clone()))
                .or_default();
            match edit {
                RawEdit::Scalar(raw) => group.overrides.push(Override {
                    address,
                    raw,
                    path,
                    previous: None,
                }),
                RawEdit::Patch(raw) => group.patches.push(ListPatchEdit { address, raw, path }),
            }
        }
        for group in groups.values_mut() {
            group.overrides.sort_unstable_by(|a, b| {
                a.path
                    .field()
                    .cmp(b.path.field())
                    .then(a.address.cmp(b.address))
            });
            group.patches.sort_unstable_by(|a, b| {
                a.path
                    .field()
                    .cmp(b.path.field())
                    .then(a.address.cmp(b.address))
            });
        }
        Ok(groups)
    }
}

pub(super) struct MountContext<'a> {
    pub enclosing: &'a Scope<'a>,
    pub prefab: &'a Scope<'a>,
    #[cfg(feature = "cook")]
    pub bindings: Option<&'a mut TemplateMountBindings>,
}

pub(crate) struct LayerContext<'a> {
    pub(in super::super) budget: &'a budget::Budget,
    pub schemas: &'a ComponentSchemaCatalog,
    pub assets: &'a BTreeMap<String, SceneAssetRecord>,
    pub asset: Option<AssetId>,
    pub kind: PrefabEdgeKind,
    pub mount_semantics: bool,
    pub provenance: Option<&'a mut BTreeMap<String, Vec<FieldLayerContribution>>>,
}
impl LayerContext<'_> {
    fn record(
        &mut self,
        path: &ComponentFieldPath,
        address: &str,
        patch: Option<&KeyedListPatch>,
    ) -> Result<(), PrefabOverrideError> {
        let Some(fields) = self.provenance.as_deref_mut() else {
            return Ok(());
        };
        let mut add = |path: &ComponentFieldPath| {
            let key = path.to_string();
            self.budget
                .charge(128 + key.len() + address.len())
                .map_err(|_| PrefabOverrideError::ContentByteLimit)?;
            fields.entry(key).or_default().push(FieldLayerContribution {
                asset: self.asset,
                kind: self.kind,
                address: address.to_owned(),
                overridden: true,
            });
            Ok::<_, PrefabOverrideError>(())
        };
        add(path)?;
        if let Some(patch) = patch {
            for (key, edits) in &patch.patch {
                for field in edits.keys() {
                    add(&ComponentFieldPath::new(
                        path.segments()
                            .iter()
                            .cloned()
                            .chain([ComponentFieldPathSegment::key(key.clone())])
                            .chain(field.segments().iter().cloned()),
                    ))?;
                }
            }
        }
        Ok(())
    }
}

// Prefixes sort before all their descendants, including across the two storage maps.
fn check_overlaps(
    mut paths: Vec<(ComponentFieldPath, &str, bool)>,
) -> Result<(), (&str, PrefabOverrideError)> {
    paths.sort_unstable();
    for pair in paths.windows(2) {
        let (a, first, is_patch) = &pair[0];
        let (b, second, other_patch) = &pair[1];
        if !paths_overlap(a, b) {
            continue;
        }
        if is_patch == other_patch {
            return Err((
                second,
                PrefabOverrideError::OverlappingField((*first).to_owned()),
            ));
        }
        let (patch, field) = if *is_patch {
            (*first, *second)
        } else {
            (*second, *first)
        };
        return Err((
            patch,
            PrefabOverrideError::OverlappingKeyedListPatch {
                patch: patch.to_owned(),
                override_address: field.to_owned(),
            },
        ));
    }
    Ok(())
}

impl ComponentEdits<'_> {
    pub(crate) fn addresses(&self) -> impl Iterator<Item = &str> {
        self.overrides
            .iter()
            .map(|e| e.address)
            .chain(self.patches.iter().map(|e| e.address))
    }
    pub(crate) fn check_declared_paths(&self) -> Result<(), (&str, PrefabOverrideError)> {
        let fields = self
            .overrides
            .iter()
            .map(|e| (e.path.field().clone(), e.address, false));
        let lists = self
            .patches
            .iter()
            .map(|e| (e.path.field().clone(), e.address, true));
        check_overlaps(fields.chain(lists).collect())
    }
    pub(crate) fn first(&self) -> &str {
        self.addresses().next().expect("nonempty edit group")
    }

    pub(crate) fn apply(
        self,
        target: EntityUuid,
        component: &ComponentTypeId,
        record: &mut SceneComponent,
        context: LayerContext<'_>,
    ) -> Result<u32, (String, PrefabOverrideError)> {
        self.apply_inner(
            target,
            component,
            record,
            context,
            None,
            |a, e| (a.to_owned(), e),
            |_| unreachable!("no mount remapping"),
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_inner<E>(
        self,
        target_id: EntityUuid,
        component: &ComponentTypeId,
        record: &mut SceneComponent,
        mut context: LayerContext<'_>,
        mut mount: Option<MountContext<'_>>,
        error: impl Fn(&str, PrefabOverrideError) -> E,
        remap_error: impl Fn(PrefabError) -> E,
    ) -> Result<u32, E> {
        let Self {
            mut overrides,
            patches,
        } = self;
        let first_address = overrides
            .first()
            .map(|e| e.address)
            .unwrap_or_else(|| patches[0].address);
        let invalid_component = |e| error(first_address, e);
        let SceneComponent::Known { version, value } = record else {
            return Err(invalid_component(PrefabOverrideError::OpaqueComponent(
                component.clone(),
            )));
        };
        let declaring_assets = context.assets;
        let schemas = context.schemas;
        let count = (overrides.len() + patches.len()) as u32;
        let schema = find_schema(schemas, component).ok_or_else(|| {
            invalid_component(PrefabOverrideError::MissingSchema(component.clone()))
        })?;
        if *version != schema.version() {
            return Err(invalid_component(PrefabOverrideError::VersionMismatch {
                stored: *version,
                current: schema.version(),
            }));
        }

        // Resolve all paths against the original component, before any key changes.
        let fields = overrides
            .iter()
            .map(|e| {
                resolve_set_path(value, e.path.field(), schema)
                    .map_err(|err| error(e.address, err.into()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let lists = patches
            .iter()
            .map(|e| {
                value
                    .resolve_path_with_schema(e.path.field(), schema)
                    .map_err(|err| error(e.address, err.into()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let paths = fields
            .iter()
            .zip(&overrides)
            .map(|(path, e)| (path.clone(), e.address, false))
            .chain(
                lists
                    .iter()
                    .zip(&patches)
                    .map(|(path, e)| (path.clone(), e.address, true)),
            );
        check_overlaps(paths.collect()).map_err(|(a, e)| error(a, e))?;

        for (edit, concrete_path) in overrides.iter_mut().zip(fields) {
            let invalid = |source| error(edit.address, source);
            let mut replacement = edit
                .path
                .decode_budgeted(edit.raw, schemas, declaring_assets, context.budget)
                .map_err(invalid)?;
            if let Some(m) = mount.as_mut() {
                #[cfg(feature = "cook")]
                let trace = m
                    .bindings
                    .as_deref_mut()
                    .map(|bindings| (bindings.trace(target_id, component), &concrete_path));
                m.enclosing
                    .remap(
                        &mut replacement,
                        Some(m.prefab),
                        #[cfg(feature = "cook")]
                        trace,
                    )
                    .map_err(&remap_error)?;
            }
            edit.previous = if context.mount_semantics {
                value.set_path(&concrete_path, replacement)
            } else {
                value.set_path_with_schema(&concrete_path, replacement, schema)
            }
            .map_err(|error| invalid(error.into()))?;
            context
                .record(edit.path.field(), edit.address, None)
                .map_err(invalid)?;
        }
        // Renames can create a second alias in the final namespace. Check both.
        let final_paths = overrides
            .iter()
            .map(|e| (e.path.field(), e.address, false))
            .chain(patches.iter().map(|e| (e.path.field(), e.address, true)));
        if final_paths.clone().any(|(path, _, _)| {
            path.segments()
                .iter()
                .any(|s| matches!(s, ComponentFieldPathSegment::Key(_)))
        }) {
            check_overlaps(
                final_paths
                    .map(|(path, addr, list)| {
                        (
                            resolve_set_path(value, path, schema).unwrap_or_else(|_| path.clone()),
                            addr,
                            list,
                        )
                    })
                    .collect(),
            )
            .map_err(|(a, e)| error(a, e))?;
        }
        for (edit, concrete_list_path) in patches.iter().zip(lists) {
            let invalid = |source| error(edit.address, source);
            let (list_shape, mut decoded) = decode_budgeted_patch(
                &edit.path,
                edit.address,
                edit.raw,
                schemas,
                declaring_assets,
                context.budget,
            )
            .map_err(invalid)?;
            #[cfg(feature = "cook")]
            let mut keyed_bindings = KeyedBindings::default();
            if let Some(m) = mount.as_mut() {
                remap_keyed_list_patch(
                    &mut decoded,
                    &list_shape,
                    m.enclosing,
                    Some(m.prefab),
                    #[cfg(feature = "cook")]
                    m.bindings.is_some().then_some(&mut keyed_bindings),
                )
                .map_err(&remap_error)?;
            }

            if let Ok(current) = value.get_path(&concrete_list_path) {
                context
                    .budget
                    .charge(current.retained_bytes().saturating_mul(2))
                    .map_err(|_| invalid(PrefabOverrideError::ContentByteLimit))?;
            }
            let current_list = value
                .read_path(&concrete_list_path)
                .map_err(|error| invalid(error.into()))?;
            let patched = decoded
                .validate_and_apply(&current_list, &list_shape)
                .map_err(|error| {
                    invalid(PrefabOverrideError::KeyedListPatch(
                        edit.address.to_owned(),
                        Box::new(error),
                    ))
                })?;

            #[cfg(feature = "cook")]
            if let Some(bindings) = mount.as_mut().and_then(|m| m.bindings.as_deref_mut()) {
                let mut trace = bindings.trace(target_id, component);
                record_keyed_list_bindings(
                    &mut trace,
                    &concrete_list_path,
                    &list_shape,
                    &current_list,
                    &patched,
                    target_id,
                    &keyed_bindings,
                )
                .map_err(&remap_error)?;
            }

            value
                .set_path(&concrete_list_path, patched)
                .map_err(|error| invalid(error.into()))?;
            context
                .record(edit.path.field(), edit.address, Some(&decoded))
                .map_err(invalid)?;
        }
        if let Err(source) = validate_component_value(schema, &*value) {
            if let Some(keys) = conflicting_list_keys(schema, value, &source)
                && let Some(edit) = overrides
                    .iter()
                    .rev()
                    .find(|edit| keys.iter().any(|key| edit.changed_key(value, key)))
            {
                return Err(error(edit.address, source.into()));
            }
            if let Some(m) = mount {
                return Err(remap_error(PrefabError::invalid_document(
                    m.enclosing.document,
                    SceneDocumentError::InvalidComponentValue {
                        entity: target_id,
                        component: component.clone(),
                        source: source.into(),
                    },
                )));
            }
            return Err(invalid_component(source.into()));
        }
        Ok(count)
    }
}
struct Override<'a> {
    address: &'a str,
    raw: &'a RawRon,
    path: PrefabOverridePath,
    previous: Option<ComponentValue>,
}

struct ListPatchEdit<'a> {
    address: &'a str,
    raw: &'a RawKeyedListPatch,
    path: PrefabOverridePath,
}

impl Override<'_> {
    fn changed_key(&self, value: &ComponentValue, key: &ComponentFieldPath) -> bool {
        let Some(relative) = key.segments().strip_prefix(self.path.field().segments()) else {
            return false;
        };
        let relative = ComponentFieldPath::new(relative.iter().cloned());
        self.previous
            .as_ref()
            .and_then(|previous| previous.get_path(&relative).ok())
            != value.get_path(key).ok()
    }
}

fn conflicting_list_keys(
    schema: &ComponentSchema,
    value: &ComponentValue,
    source: &ComponentCodecError,
) -> Option<[ComponentFieldPath; 2]> {
    if !matches!(source, ComponentCodecError::InvalidField { .. }) {
        return None;
    }
    let (field, error) = schema.fields().iter().find_map(|field| {
        let error = field
            .validate_value(value.get_path(field.path()).ok()?)
            .err()?;
        Some((field, error))
    })?;
    if !matches!(error.kind, ComponentShapeErrorKind::DuplicateListKey(_)) {
        return None;
    }
    let (ComponentFieldPathSegment::Index(duplicate), relative) =
        error.path.segments().split_last()?
    else {
        return None;
    };
    let ValueShape::Declared(shape) = nested_shape(field.shape(), relative)? else {
        return None;
    };
    let member = KeyedListDescriptor::new(&shape)?.key;
    let list_path =
        ComponentFieldPath::new(field.path().segments().iter().chain(relative).cloned());
    let ComponentValue::List(items) = value.get_path(&list_path).ok()? else {
        return None;
    };
    let duplicate_index = usize::try_from(*duplicate).ok()?;
    let repeated_key = items.get(duplicate_index)?.get(&member.name)?;
    let first = items
        .iter()
        .take(duplicate_index)
        .position(|item| item.get(&member.name) == Some(repeated_key))?;
    Some([u32::try_from(first).ok()?, *duplicate].map(|index| {
        ComponentFieldPath::new(list_path.segments().iter().cloned().chain([
            ComponentFieldPathSegment::index(index),
            ComponentFieldPathSegment::field(&member.name),
        ]))
    }))
}
