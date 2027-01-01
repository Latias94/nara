use std::collections::{BTreeMap, BTreeSet};

use crate::{
    ComponentFieldPath, ComponentFloat, ComponentNumericInterval, ComponentValue, ComponentValueRef,
};

use super::{
    ComponentCapability, ComponentFieldEditorHint, ComponentFieldId, ComponentFieldSchema,
    ComponentMemberPath, ComponentNumericDomain, ComponentShapeError, ComponentShapeErrorKind,
    ComponentValueKind, ComponentValueShape, validation::shape_error,
};

impl ComponentFieldSchema {
    #[must_use]
    pub fn required(
        id: ComponentFieldId,
        alias: impl Into<String>,
        path: ComponentFieldPath,
        shape: impl Into<ComponentValueShape>,
    ) -> Self {
        Self {
            id,
            aliases: vec![alias.into()],
            path,
            shape: shape.into(),
            required: true,
            capabilities: BTreeSet::new(),
            default_value: None,
            choices: Vec::new(),
            step: None,
            unit: None,
            tooltip: None,
            editor_hint: None,
            member_tombstones: Vec::new(),
            attributes: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn optional(
        id: ComponentFieldId,
        alias: impl Into<String>,
        path: ComponentFieldPath,
        shape: impl Into<ComponentValueShape>,
    ) -> Self {
        let mut field =
            Self::required(id, alias, path, ComponentValueShape::optional(shape.into()));
        field.required = false;
        field
    }

    #[must_use]
    pub fn optional_with_default(
        id: ComponentFieldId,
        alias: impl Into<String>,
        path: ComponentFieldPath,
        shape: impl Into<ComponentValueShape>,
        default_value: ComponentValue,
    ) -> Self {
        Self::optional(id, alias, path, shape).with_default_value(default_value)
    }

    #[must_use]
    pub fn with_aliases(mut self, aliases: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.aliases.extend(aliases.into_iter().map(Into::into));
        self
    }

    #[must_use]
    pub fn attributes(&self) -> &BTreeMap<String, ComponentValue> {
        &self.attributes
    }

    #[must_use]
    pub fn attribute(&self, key: &str) -> Option<&ComponentValue> {
        self.attributes.get(key)
    }

    #[must_use]
    pub fn with_attribute(self, key: impl Into<String>, value: ComponentValue) -> Self {
        self.with_attributes([(key, value)])
    }

    #[must_use]
    pub fn with_attributes(
        mut self,
        attributes: impl IntoIterator<Item = (impl Into<String>, ComponentValue)>,
    ) -> Self {
        self.attributes.extend(
            attributes
                .into_iter()
                .map(|(key, value)| (key.into(), value)),
        );
        self
    }

    /// Sets the accepted values of a string field.
    #[must_use]
    pub fn with_choices(mut self, choices: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.choices = choices.into_iter().map(Into::into).collect();
        self
    }

    #[must_use]
    pub fn choices(&self) -> &[String] {
        &self.choices
    }

    #[must_use]
    pub fn with_default_value(mut self, value: ComponentValue) -> Self {
        self.default_value = Some(value);
        self
    }

    #[must_use]
    pub fn with_step(mut self, step: ComponentFloat) -> Self {
        self.step = Some(step);
        self
    }

    #[must_use]
    pub fn step(&self) -> Option<f64> {
        self.step.map(ComponentFloat::get)
    }

    #[must_use]
    pub fn with_unit(mut self, unit: impl Into<String>) -> Self {
        self.unit = Some(unit.into());
        self
    }

    #[must_use]
    pub fn unit(&self) -> Option<&str> {
        self.unit.as_deref()
    }

    #[must_use]
    pub fn with_tooltip(mut self, tooltip: impl Into<String>) -> Self {
        self.tooltip = Some(tooltip.into());
        self
    }

    #[must_use]
    pub fn tooltip(&self) -> Option<&str> {
        self.tooltip.as_deref()
    }

    #[must_use]
    pub fn is_read_only(&self) -> bool {
        !self.has_capability(ComponentCapability::Edit)
    }

    #[doc(hidden)]
    #[must_use]
    pub fn with_reference_capabilities(mut self) -> Self {
        if self.shape.validate().is_err() {
            return self;
        }
        if self.shape.declares_kind(ComponentValueKind::AssetRef) {
            self.capabilities.insert(ComponentCapability::AssetRef);
        }
        if self.shape.declares_kind(ComponentValueKind::EntityRef) {
            self.capabilities.insert(ComponentCapability::EntityRef);
        }
        self
    }

    #[must_use]
    pub fn with_editor_hint(mut self, hint: impl Into<Option<ComponentFieldEditorHint>>) -> Self {
        self.editor_hint = hint.into();
        self
    }

    #[must_use]
    pub const fn editor_hint(&self) -> Option<ComponentFieldEditorHint> {
        self.editor_hint
    }

    #[must_use]
    pub fn with_member_tombstones(
        mut self,
        tombstones: impl IntoIterator<Item = ComponentMemberPath>,
    ) -> Self {
        self.member_tombstones.extend(tombstones);
        self
    }

    #[must_use]
    pub fn with_numeric_domain(
        mut self,
        domain: impl Into<Option<ComponentNumericDomain>>,
    ) -> Self {
        self.shape = self.shape.with_numeric_domain(domain);
        self
    }

    #[must_use]
    pub fn with_numeric_interval(
        mut self,
        interval: impl Into<Option<ComponentNumericInterval>>,
    ) -> Self {
        self.shape = self.shape.with_numeric_interval(interval);
        self
    }

    #[must_use]
    pub fn with_capability(mut self, capability: ComponentCapability) -> Self {
        self.capabilities.insert(capability);
        self
    }

    #[must_use]
    pub fn with_capabilities(
        mut self,
        capabilities: impl IntoIterator<Item = ComponentCapability>,
    ) -> Self {
        self.capabilities.extend(capabilities);
        self
    }

    #[must_use]
    pub const fn id(&self) -> &ComponentFieldId {
        &self.id
    }

    #[must_use]
    pub fn aliases(&self) -> &[String] {
        &self.aliases
    }

    #[must_use]
    pub const fn path(&self) -> &ComponentFieldPath {
        &self.path
    }

    #[must_use]
    pub fn value_kind(&self) -> ComponentValueKind {
        self.shape.value_kind()
    }

    #[must_use]
    pub fn numeric_domain(&self) -> Option<ComponentNumericDomain> {
        self.shape.numeric_domain()
    }

    #[must_use]
    pub fn numeric_interval(&self) -> Option<ComponentNumericInterval> {
        self.shape.numeric_interval()
    }

    #[must_use]
    pub const fn shape(&self) -> &ComponentValueShape {
        &self.shape
    }

    /// Checks the declared wire kind, finite numeric domain and validation interval.
    ///
    /// Optional fields retain their explicit-null semantics. Native codecs may impose further
    /// component-specific invariants that are not represented by this schema.
    #[must_use]
    pub fn accepts_value<'a>(&self, value: impl Into<ComponentValueRef<'a>>) -> bool {
        self.validate_value(value).is_ok()
    }

    pub fn validate_value<'a>(
        &self,
        value: impl Into<ComponentValueRef<'a>>,
    ) -> Result<(), ComponentShapeError> {
        let value = value.into();
        // The first path segment selects the root field. Deeper segments consume its budget.
        let outer_depth = self.path.segments().len().saturating_sub(1);
        self.shape.validate_value_at(value, outer_depth)?;
        if !self.choices.is_empty()
            && let Some(text) = value.as_str()
            && !self.choices.iter().any(|choice| choice == text)
        {
            return Err(shape_error(
                &[],
                ComponentShapeErrorKind::UndeclaredChoice(text.into()),
            ));
        }
        Ok(())
    }

    #[must_use]
    pub const fn is_required(&self) -> bool {
        self.required
    }

    #[must_use]
    /// The canonical field value restored when the field is absent from an authored record.
    pub const fn default_value(&self) -> Option<&ComponentValue> {
        self.default_value.as_ref()
    }

    #[must_use]
    pub fn has_capability(&self, capability: ComponentCapability) -> bool {
        self.capabilities.contains(&capability)
    }
}
