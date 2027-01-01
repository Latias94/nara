use std::{collections::BTreeMap, fmt};

use crate::ComponentFieldPath;

fn same_members<T: Ord>(left: &[T], right: &[T]) -> bool {
    if left == right {
        return true;
    }
    if left.len() != right.len() {
        return false;
    }
    let mut left: Vec<_> = left.iter().collect();
    let mut right: Vec<_> = right.iter().collect();
    left.sort_unstable();
    right.sort_unstable();
    left == right
}

use super::{
    ComponentEnumVariant, ComponentFieldSchema, ComponentSchema, ComponentSchemaCatalog,
    ComponentShapeMember, ComponentTypeId, ComponentValue, ComponentValueShape,
};

/// Paths use canonical field syntax, with [] and {} for collection declarations.
/// Enum indices are the explicit wire discriminants, independent of declaration order.
#[derive(Debug, Clone, PartialEq)]
pub enum SchemaChangeKind {
    ComponentAdded {
        type_id: ComponentTypeId,
        version: u32,
    },
    ComponentRemoved {
        type_id: ComponentTypeId,
        version: u32,
    },
    VersionChanged {
        type_id: ComponentTypeId,
        from: u32,
        to: u32,
    },
    /// A root entry with two absent values denotes otherwise unexplained wire hash drift.
    SameVersionDefaultDrift {
        type_id: ComponentTypeId,
        version: u32,
        field_path: String,
        old_default: Option<ComponentValue>,
        new_default: Option<ComponentValue>,
        postcard_hash_changed: bool,
    },
    FieldAdded {
        type_id: ComponentTypeId,
        field_path: String,
    },
    FieldRemoved {
        type_id: ComponentTypeId,
        field_path: String,
    },
    FieldShapeChanged {
        type_id: ComponentTypeId,
        field_path: String,
        old_shape: String,
        new_shape: String,
    },
    FieldConstraintChanged {
        type_id: ComponentTypeId,
        field_path: String,
        detail: String,
    },
    EnumVariantAdded {
        type_id: ComponentTypeId,
        path: String,
        variant: String,
    },
    EnumVariantRemoved {
        type_id: ComponentTypeId,
        path: String,
        variant: String,
    },
    EnumVariantDiscriminantChanged {
        type_id: ComponentTypeId,
        path: String,
        variant: String,
        old_index: usize,
        new_index: usize,
    },
    EnumVariantShapeChanged {
        type_id: ComponentTypeId,
        path: String,
        variant: String,
        old_shape: String,
        new_shape: String,
    },
    DisplayMetadataOnly {
        type_id: ComponentTypeId,
        target: String,
        detail: String,
    },
}

use SchemaChangeKind as Change;

/// A comparison of the source declarations and the hashes stored in cooked columns.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SchemaDiff {
    changes: Vec<Change>,
    recook: bool,
}

impl SchemaDiff {
    #[must_use]
    pub fn between(old: &ComponentSchemaCatalog, new: &ComponentSchemaCatalog) -> Self {
        Self::between_schemas(old.components(), new.components())
    }

    /// Each input represents one catalog with unique component IDs.
    #[must_use]
    pub fn between_schemas(old: &[ComponentSchema], new: &[ComponentSchema]) -> Self {
        let mut diff = Self::default();
        for (id, (before, after)) in pairs(old, new, ComponentSchema::id) {
            match (before, after) {
                (Some(old), Some(new)) => {
                    let hash_changed = old.postcard_schema_hash() != new.postcard_schema_hash();
                    diff.recook |= hash_changed || old.supports_postcard != new.supports_postcard;
                    Comparison {
                        id,
                        version: old.version.get(),
                        same_version: old.version == new.version,
                        hash_changed,
                        changes: &mut diff.changes,
                    }
                    .component(old, new);
                }
                (None, Some(new)) => diff.changes.push(Change::ComponentAdded {
                    type_id: id.clone(),
                    version: new.version.get(),
                }),
                (Some(old), None) => {
                    diff.recook = true;
                    diff.changes.push(Change::ComponentRemoved {
                        type_id: id.clone(),
                        version: old.version.get(),
                    });
                }
                (None, None) => unreachable!(),
            }
        }
        diff
    }

    #[must_use]
    pub fn changes(&self) -> &[SchemaChangeKind] {
        &self.changes
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    #[must_use]
    pub fn has_breaking_changes(&self) -> bool {
        self.recook || self.requires_source_migration()
    }

    #[must_use]
    pub fn has_same_version_default_drift(&self) -> bool {
        self.same_version_default_drifts().next().is_some()
    }

    pub fn same_version_default_drifts(&self) -> impl Iterator<Item = &SchemaChangeKind> {
        self.changes
            .iter()
            .filter(|change| matches!(change, Change::SameVersionDefaultDrift { .. }))
    }

    /// Conservative source review for existing records, including elided defaults.
    #[must_use]
    pub fn requires_source_migration(&self) -> bool {
        self.changes.iter().any(|change| {
            !matches!(
                change,
                Change::ComponentAdded { .. }
                    | Change::DisplayMetadataOnly { .. }
                    | Change::EnumVariantAdded { .. }
            )
        })
    }

    #[must_use]
    pub fn requires_binary_recook(&self) -> bool {
        self.recook
    }

    #[must_use]
    pub fn display_only(&self) -> bool {
        !self.is_empty()
            && !self.recook
            && self
                .changes
                .iter()
                .all(|change| matches!(change, Change::DisplayMetadataOnly { .. }))
    }
}

impl fmt::Display for SchemaDiff {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for change in &self.changes {
            writeln!(formatter, "{change:?}")?;
        }
        Ok(())
    }
}

type Pair<'a, T> = (Option<&'a T>, Option<&'a T>);

fn pairs<'a, T, K: Ord + ?Sized>(
    old: &'a [T],
    new: &'a [T],
    key: impl Fn(&'a T) -> &'a K,
) -> BTreeMap<&'a K, Pair<'a, T>> {
    let mut entries = BTreeMap::new();
    for item in old {
        entries.insert(key(item), (Some(item), None));
    }
    for item in new {
        entries.entry(key(item)).or_default().1 = Some(item);
    }
    entries
}

struct Comparison<'a> {
    id: &'a ComponentTypeId,
    version: u32,
    same_version: bool,
    hash_changed: bool,
    changes: &'a mut Vec<Change>,
}

impl Comparison<'_> {
    fn component(&mut self, old: &ComponentSchema, new: &ComponentSchema) {
        let start = self.changes.len();
        if !self.same_version {
            self.changes.push(Change::VersionChanged {
                type_id: self.id.clone(),
                from: self.version,
                to: new.version.get(),
            });
        }
        self.defaults(
            "<root>",
            old.authoring_initial_value(),
            new.authoring_initial_value(),
        );
        if old.capabilities != new.capabilities
            || old.supports_postcard != new.supports_postcard
            || !same_members(&old.field_tombstones, &new.field_tombstones)
        {
            self.constraint("<root>", "component capabilities, codec or tombstones");
        }
        if old.group != new.group
            || !same_members(&old.aliases, &new.aliases)
            || old.attributes != new.attributes
        {
            self.display("<root>", "group, aliases or attributes");
        }
        for (path, (before, after)) in pairs(&old.fields, &new.fields, ComponentFieldSchema::path) {
            let path = path.to_string();
            match (before, after) {
                (Some(before), Some(after)) => self.field(&path, before, after),
                (None, Some(_)) => self.field_presence(path, true),
                (Some(_), None) => self.field_presence(path, false),
                (None, None) => unreachable!(),
            }
        }
        if self.same_version
            && self.hash_changed
            && self.changes[start..]
                .iter()
                .all(|change| matches!(change, Change::DisplayMetadataOnly { .. }))
        {
            self.drift("<root>", None, None);
        }
    }

    fn field(&mut self, path: &str, old: &ComponentFieldSchema, new: &ComponentFieldSchema) {
        self.defaults(path, old.default_value(), new.default_value());
        self.shape(path, &old.shape, &new.shape);
        if old.id != new.id || !same_members(&old.member_tombstones, &new.member_tombstones) {
            self.constraint(path, "field identity or member tombstones");
        }
        if old.required != new.required {
            self.constraint(path, "required");
        }
        if old.choices != new.choices {
            self.constraint(path, "choices");
        }
        if old.capabilities != new.capabilities {
            self.constraint(path, "field capabilities");
        }
        if !same_members(&old.aliases, &new.aliases)
            || old.attributes != new.attributes
            || old.tooltip != new.tooltip
            || old.unit != new.unit
            || old.step != new.step
            || old.editor_hint != new.editor_hint
        {
            self.display(path, "field aliases, attributes or inspector hints");
        }
    }

    fn shape(&mut self, path: &str, old: &ComponentValueShape, new: &ComponentValueShape) {
        use ComponentValueShape as Shape;
        match (old, new) {
            (Shape::Enum { variants: before }, Shape::Enum { variants: after }) => {
                self.variants(path, before, after)
            }
            (Shape::Record { members: before }, Shape::Record { members: after }) => {
                self.members(path, before, after)
            }
            (Shape::Optional { value: before }, Shape::Optional { value: after }) => {
                self.shape(path, before, after)
            }
            (Shape::List { item: before }, Shape::List { item: after })
            | (Shape::Set { item: before }, Shape::Set { item: after }) => {
                self.shape(&format!("{path}[]"), before, after)
            }
            (
                Shape::KeyedList {
                    item: before,
                    key: old_key,
                },
                Shape::KeyedList {
                    item: after,
                    key: new_key,
                },
            ) => {
                if old_key != new_key {
                    self.constraint(path, "list key");
                }
                self.shape(&format!("{path}[]"), before, after);
            }
            (Shape::Map { value: before }, Shape::Map { value: after }) => {
                self.shape(&format!("{path}{{}}"), before, after)
            }
            // Composite shapes can compare equal while containing bit-distinct defaults.
            _ if old == new => {}
            (Shape::Scalar { kind: before, .. }, Shape::Scalar { kind: after, .. })
                if before == after && old.numeric_domain() == new.numeric_domain() =>
            {
                self.constraint(path, "numeric interval");
            }
            (Shape::Bitmask { bits: before, .. }, Shape::Bitmask { bits: after, .. })
                if before == after =>
            {
                self.display(path, "bitmask registry");
            }
            _ => self.changes.push(Change::FieldShapeChanged {
                type_id: self.id.clone(),
                field_path: path.to_owned(),
                old_shape: format!("{old:?}"),
                new_shape: format!("{new:?}"),
            }),
        }
    }

    fn members(&mut self, path: &str, old: &[ComponentShapeMember], new: &[ComponentShapeMember]) {
        for (name, (before, after)) in pairs(old, new, |member| member.name.as_str()) {
            let member = ComponentFieldPath::from_fields([name]).to_string();
            let field = if path == "<root>" {
                member
            } else if member.starts_with('[') {
                format!("{path}{member}")
            } else {
                format!("{path}.{member}")
            };
            match (before, after) {
                (Some(before), Some(after)) => {
                    self.defaults(
                        &field,
                        before.default_value.as_ref(),
                        after.default_value.as_ref(),
                    );
                    if before.choices != after.choices
                        || before.id != after.id
                        || before.record_geometry != after.record_geometry
                    {
                        self.constraint(&field, "member identity, geometry or choices");
                    }
                    self.shape(&field, &before.shape, &after.shape);
                }
                (None, Some(_)) => self.field_presence(field, true),
                (Some(_), None) => self.field_presence(field, false),
                (None, None) => unreachable!(),
            }
        }
    }

    fn variants(&mut self, path: &str, old: &[ComponentEnumVariant], new: &[ComponentEnumVariant]) {
        for (name, (before, after)) in pairs(old, new, |variant| variant.name.as_str()) {
            let type_id = self.id.clone();
            let path = path.to_owned();
            let variant = name.to_owned();
            match (before, after) {
                (None, Some(_)) => self.changes.push(Change::EnumVariantAdded {
                    type_id,
                    path,
                    variant,
                }),
                (Some(_), None) => self.changes.push(Change::EnumVariantRemoved {
                    type_id,
                    path,
                    variant,
                }),
                (Some(before), Some(after)) => {
                    if before.discriminant != after.discriminant {
                        self.changes.push(Change::EnumVariantDiscriminantChanged {
                            type_id: type_id.clone(),
                            path: path.clone(),
                            variant: variant.clone(),
                            old_index: usize::from(before.discriminant),
                            new_index: usize::from(after.discriminant),
                        });
                    }
                    let start = self.changes.len();
                    if let (Some(before), Some(after)) = (&before.payload, &after.payload) {
                        self.shape(&format!("{path}#{variant}"), before, after);
                    }
                    if before.payload.is_some() != after.payload.is_some()
                        || self.changes[start..]
                            .iter()
                            .any(|change| !matches!(change, Change::DisplayMetadataOnly { .. }))
                    {
                        self.changes.push(Change::EnumVariantShapeChanged {
                            type_id,
                            path,
                            variant,
                            old_shape: format!("{:?}", before.payload),
                            new_shape: format!("{:?}", after.payload),
                        });
                    }
                }
                (None, None) => unreachable!(),
            }
        }
    }

    fn field_presence(&mut self, field_path: String, added: bool) {
        let type_id = self.id.clone();
        self.changes.push(if added {
            Change::FieldAdded {
                type_id,
                field_path,
            }
        } else {
            Change::FieldRemoved {
                type_id,
                field_path,
            }
        });
    }

    fn defaults(&mut self, path: &str, old: Option<&ComponentValue>, new: Option<&ComponentValue>) {
        let equal = match (old, new) {
            (Some(a), Some(b)) => crate::same_representation(a, b),
            (None, None) => true,
            _ => false,
        };
        if self.same_version && !equal {
            self.drift(path, old, new);
        }
    }

    fn drift(&mut self, path: &str, old: Option<&ComponentValue>, new: Option<&ComponentValue>) {
        self.changes.push(Change::SameVersionDefaultDrift {
            type_id: self.id.clone(),
            version: self.version,
            field_path: path.to_owned(),
            old_default: old.cloned(),
            new_default: new.cloned(),
            postcard_hash_changed: self.hash_changed,
        });
    }

    fn constraint(&mut self, path: &str, detail: &str) {
        self.changes.push(Change::FieldConstraintChanged {
            type_id: self.id.clone(),
            field_path: path.to_owned(),
            detail: detail.to_owned(),
        });
    }

    fn display(&mut self, target: &str, detail: &str) {
        if !self.same_version || self.hash_changed {
            return;
        }
        self.changes.push(Change::DisplayMetadataOnly {
            type_id: self.id.clone(),
            target: target.to_owned(),
            detail: detail.to_owned(),
        });
    }
}
