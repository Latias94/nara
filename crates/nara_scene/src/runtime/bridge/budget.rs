use super::*;
use nara_reflect::{ActionParamSchema, ComponentFieldPathSegment};

#[derive(Clone, Copy)]
pub(super) struct ResponseBudget(pub(super) usize);

impl ResponseBudget {
    pub(super) fn reserve<T>(&mut self, count: usize) -> Result<(), RuntimeBridgeError> {
        self.reserve_bytes(count.saturating_mul(std::mem::size_of::<T>()))
    }

    pub(super) fn reserve_bytes(&mut self, bytes: usize) -> Result<(), RuntimeBridgeError> {
        self.0 = self
            .0
            .checked_sub(bytes)
            .ok_or(RuntimeBridgeError::ResponseBudgetExceeded)?;
        Ok(())
    }

    // Count logical payload bytes, including inline list and map storage. The returned clone
    // owns compact strings, keys and vectors so uncharged allocator slack cannot escape.
    pub(super) fn reserve_value(
        &mut self,
        value: &ComponentValue,
    ) -> Result<ComponentValue, RuntimeBridgeError> {
        self.reserve_bytes(Self::value_bytes(value))?;
        Ok(value.clone())
    }

    pub(super) fn value_bytes(root: &ComponentValue) -> usize {
        fn visit(value: &ComponentValue, depth: usize) -> usize {
            // Stay within the depth supported by the wire codecs, including the envelope.
            if depth > 48 {
                return usize::MAX;
            }
            match value {
                ComponentValue::Null
                | ComponentValue::Bool(_)
                | ComponentValue::I64(_)
                | ComponentValue::U64(_)
                | ComponentValue::F64(_)
                | ComponentValue::AssetReference(_)
                | ComponentValue::EntityReference(_) => 0,
                ComponentValue::String(text) => text.len(),
                ComponentValue::List(items) => items
                    .iter()
                    .fold(size_of_val(items.as_slice()), |total, child| {
                        total.saturating_add(visit(child, depth + 1))
                    }),
                ComponentValue::Map(entries) => entries.iter().fold(
                    entries
                        .len()
                        .saturating_mul(size_of::<(String, ComponentValue)>()),
                    |total, (key, child)| {
                        total
                            .saturating_add(key.len())
                            .saturating_add(visit(child, depth + 1))
                    },
                ),
                ComponentValue::PackedU16(items) => size_of_val(items.as_slice()),
                ComponentValue::PackedU32(items) => size_of_val(items.as_slice()),
                ComponentValue::PackedI32(items) => size_of_val(items.as_slice()),
                ComponentValue::PackedF32(items) => size_of_val(items.as_slice()),
                ComponentValue::Bytes(bytes) => bytes.len(),
            }
        }
        visit(root, 0)
    }

    pub(super) fn reserve_error(
        &mut self,
        error: &RuntimeBridgeError,
    ) -> Result<(), RuntimeBridgeError> {
        match error {
            RuntimeBridgeError::Action(action) => match action {
                RuntimeActionError::Handler(message) => self.reserve_bytes(message.len()),
                RuntimeActionError::UnknownAction(id) => self.reserve_bytes(id.as_str().len()),
                RuntimeActionError::MissingArgument { action, name }
                | RuntimeActionError::UnknownArgument { action, name }
                | RuntimeActionError::ArgumentKind { action, name, .. } => {
                    self.reserve_bytes(action.as_str().len())?;
                    self.reserve_bytes(name.len())
                }
                RuntimeActionError::QueueFull => Ok(()),
            },
            RuntimeBridgeError::Access(access) => self.reserve_bytes(access.to_string().len()),
            _ => Ok(()),
        }
    }

    fn reserve_field_scope(&mut self, scope: &FieldScope) -> Result<(), RuntimeBridgeError> {
        if let FieldScope::AllowList(paths) = scope {
            self.reserve::<ComponentFieldPath>(paths.len())?;
            for path in paths {
                self.reserve::<ComponentFieldPathSegment>(path.segments().len())?;
                for segment in path.segments() {
                    if let ComponentFieldPathSegment::Field(name)
                    | ComponentFieldPathSegment::Variant(name) = segment
                    {
                        self.reserve_bytes(name.len())?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn reserve_capabilities(
        &mut self,
        components: &[RuntimeComponentCapability],
        actions: &[ActionDescriptor],
    ) -> Result<(), RuntimeBridgeError> {
        self.reserve::<RuntimeComponentCapability>(components.len())?;
        for capability in components {
            self.reserve_bytes(capability.component.as_str().len())?;
            self.reserve_field_scope(&capability.permissions.read)?;
            self.reserve_field_scope(&capability.permissions.write)?;
        }
        self.reserve::<ActionDescriptor>(actions.len())?;
        for action in actions {
            self.reserve_bytes(action.id.as_str().len())?;
            self.reserve_bytes(action.doc.len())?;
            self.reserve::<ActionParamSchema>(action.params.len())?;
            for param in &action.params {
                self.reserve_bytes(param.name.len())?;
                self.reserve_bytes(param.doc.len())?;
            }
        }
        Ok(())
    }
}
