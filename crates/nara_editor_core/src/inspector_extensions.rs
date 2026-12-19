//! Presentation-only hooks. Editing remains the responsibility of the schema-backed Inspector.
use std::{cmp::Reverse, sync::Arc};

use nara_reflect::{
    ComponentFieldPath, ComponentFieldSchema, ComponentNumericInterval, ComponentTypeId,
    ComponentValue, ComponentValueKind, ComponentValueShape,
};
use nara_scene::authoring::SceneDocument;

use crate::{
    AccessState, AggregateState, EditorExtensionId, ExtensionCatalog, InspectorAccessReason,
    InspectorField, InspectorTargetState, PersistentSource,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InspectorExtensionMode {
    Decorate,
    Replace,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InspectorFieldMatcher {
    ExactField {
        component: ComponentTypeId,
        path: ComponentFieldPath,
    },
    FieldAttribute {
        key: String,
    },
    /// Case-insensitive Schema value kind or narrower numeric domain (e.g. U64 or u32).
    ValueShape {
        shape: String,
    },
}

impl InspectorFieldMatcher {
    fn specificity(&self, context: &InspectorFieldContext<'_>) -> Option<u8> {
        match self {
            Self::ExactField { component, path } => {
                (component == context.component && path == context.path).then_some(3)
            }
            Self::FieldAttribute { key } => context.schema.attribute(key).map(|_| 2),
            Self::ValueShape { shape } => {
                let matches =
                    shape.eq_ignore_ascii_case(&format!("{:?}", context.shape.value_kind()))
                        || context.shape.numeric_domain().is_some_and(|domain| {
                            shape.eq_ignore_ascii_case(&format!("{domain:?}"))
                        });
                matches.then_some(1)
            }
        }
    }
}

/// Borrows one projection for the duration of a computation. The preview includes
/// prefab expansion and sibling entities, even when only one row is selected.
pub struct InspectorFieldContext<'a> {
    pub component: &'a ComponentTypeId,
    pub path: &'a ComponentFieldPath,
    pub schema: &'a ComponentFieldSchema,
    pub shape: &'a ComponentValueShape,
    pub value: Option<&'a ComponentValue>,
    pub is_mixed: bool,
    pub is_prefab_override: bool,
    pub is_writable: bool,
    pub readonly_reason: Option<InspectorAccessReason>,
    pub range: Option<ComponentNumericInterval>,
    pub unit: Option<&'a str>,
    pub targets: &'a [InspectorTargetState],
    pub document: &'a SceneDocument,
}

impl InspectorField {
    pub fn context<'a>(
        &'a self,
        component: &'a ComponentTypeId,
        document: &'a SceneDocument,
    ) -> InspectorFieldContext<'a> {
        let targets = &self.state.targets;
        let readonly_reason = targets.iter().find_map(|target| match target.access {
            AccessState::Editable => None,
            AccessState::ReadOnly { reason } | AccessState::LiveReadOnly { reason } => Some(reason),
        });
        InspectorFieldContext {
            component,
            path: self.schema.path(),
            schema: &self.schema,
            shape: self.schema.shape(),
            value: targets
                .first()
                .filter(|_| self.state.aggregate == AggregateState::Uniform)
                .and_then(InspectorTargetState::displayed_value),
            is_mixed: self.state.aggregate == AggregateState::Mixed,
            is_prefab_override: targets.iter().any(|target| {
                matches!(
                    target.persistent_source,
                    Some(PersistentSource::PrefabOverride { .. })
                )
            }),
            is_writable: readonly_reason.is_none() && !targets.is_empty(),
            readonly_reason,
            range: self.schema.numeric_interval(),
            unit: self.schema.unit(),
            targets,
            document,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum InspectorControlSpec {
    Slider {
        min: f64,
        max: f64,
        step: f64,
        unit: Option<String>,
    },
    ReadOnlyBadge {
        label: String,
        text: String,
    },
    ReadOnlyColumn {
        label: String,
        text: String,
    },
    PercentageBar {
        label: String,
        ratio: f64,
    },
}

impl InspectorControlSpec {
    fn supported(&self, context: &InspectorFieldContext<'_>, mode: InspectorExtensionMode) -> bool {
        match self {
            Self::Slider { min, max, step, .. } => {
                mode == InspectorExtensionMode::Replace
                    && matches!(
                        context.shape,
                        ComponentValueShape::Scalar {
                            kind: ComponentValueKind::I64
                                | ComponentValueKind::U64
                                | ComponentValueKind::F64,
                            ..
                        }
                    )
                    && min < max
                    && (max - min).is_finite()
                    && step.is_finite()
                    && *step > 0.0
            }
            Self::PercentageBar { ratio, .. } => (0.0..=1.0).contains(ratio),
            Self::ReadOnlyBadge { .. } | Self::ReadOnlyColumn { .. } => true,
        }
    }
}

pub type InspectorControlProvider =
    Arc<dyn Fn(&InspectorFieldContext<'_>) -> Option<InspectorControlSpec> + Send + Sync>;

#[derive(Clone)]
pub struct InspectorFieldExtension {
    pub id: EditorExtensionId,
    pub owner: String,
    pub mode: InspectorExtensionMode,
    pub matcher: InspectorFieldMatcher,
    /// Higher values win. Equal values (default zero) use matcher specificity.
    pub priority_override: Option<i32>,
    pub compute: InspectorControlProvider,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectorExtensionConflict {
    pub component: ComponentTypeId,
    pub path: ComponentFieldPath,
    pub candidates: Vec<EditorExtensionId>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct InspectorResolution {
    pub replacement: Option<(EditorExtensionId, InspectorControlSpec)>,
    pub decorations: Vec<(EditorExtensionId, InspectorControlSpec)>,
    pub conflicts: Vec<InspectorExtensionConflict>,
}

impl ExtensionCatalog {
    pub fn resolve_inspector(&self, context: &InspectorFieldContext<'_>) -> InspectorResolution {
        let mut matches: Vec<_> = self
            .inspector_fields
            .values()
            .filter_map(|extension| {
                let specificity = extension.matcher.specificity(context)?;
                Some((
                    (extension.priority_override.unwrap_or_default(), specificity),
                    extension,
                ))
            })
            .collect();
        // Preserve the catalog's stable ID order within each priority.
        matches.sort_by_key(|(rank, _)| Reverse(*rank));
        let mut result = InspectorResolution::default();
        let mut best = None;
        let mut candidates = Vec::new();
        for (rank, extension) in matches {
            if extension.mode == InspectorExtensionMode::Replace
                && best.is_some_and(|top| rank < top)
            {
                continue;
            }
            let Some(spec) =
                (extension.compute)(context).filter(|s| s.supported(context, extension.mode))
            else {
                continue;
            };
            let control = (extension.id.clone(), spec);
            match extension.mode {
                InspectorExtensionMode::Decorate => result.decorations.push(control),
                InspectorExtensionMode::Replace => {
                    best = Some(rank);
                    candidates.push(extension.id.clone());
                    result.replacement = Some(control);
                }
            }
        }
        if candidates.len() > 1 {
            result.replacement = None;
            result.conflicts.push(InspectorExtensionConflict {
                component: context.component.clone(),
                path: context.path.clone(),
                candidates,
            });
        }
        result
    }
}
