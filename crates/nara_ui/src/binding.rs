//! Typed bindings between gameplay state and the host paths of mounted Fret documents.

use std::{collections::HashMap, sync::Arc};

use fret_core::{EditPhase, UiAction};
use fret_data::{DataStore, UiValue};
use nara_app::{
    App, CoreStage, FrameCleanup, FrameCleanupSet, FrameExecutionStart, FrameIntent,
    FrameIntentSet, PluginError, RealTime,
};
use nara_ecs::{
    Commands, Component, DetectChanges, DetectChangesMut, Entity, IntoScheduleConfigs, Mut,
    NonSend, NonSendMut, Query, Ref, Res, ResMut, Resource, SystemSet, World,
    bevy_ecs::{
        component::Mutable,
        message::{MessageCursor, Messages},
        system::ScheduleSystem,
    },
};
use nara_input::InputSet;

use crate::{UI_PLUGIN_ID, Ui, UiActionEvent, UiId};

/// Opts gameplay fields into projection and committed UI edits.
///
/// Implementations can use [`fret_data::UiValueCodec`] to convert individual typed fields.
/// Views also retain their own state in Fret, including local paths, focus, and edit drafts.
pub trait UiBindable {
    /// Dotted field paths relative to the binding's prefix, such as `audio.volume`.
    const FIELDS: &'static [&'static str];

    /// Projects a field into the document. `None` publishes [`UiValue::Null`].
    fn ui_field(&self, field: &str) -> Option<UiValue>;

    /// Applies a committed value and returns whether gameplay state changed.
    ///
    /// Return `true` for every mutation to gameplay state. Rejected values, read-only fields,
    /// and no-op edits return `false`.
    fn set_ui_field(&mut self, _field: &str, _value: &UiValue) -> bool {
        false
    }
}

/// Projects changed ECS values in [`CoreStage::Extract`], before Fret prepares the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct UiBindingSet;

/// Installs bindings to a specific mounted UI during [`App`] configuration.
///
/// Use an empty prefix for fields at the document root. Each host path in a document has one
/// binding. Fret owns local paths, tokens, and other non-writable paths. A missing source
/// suspends projection and edits until it is available again.
///
/// The built-in binding writes to ECS only on [`EditPhase::Commit`], in message order before
/// simulation. All [`UiActionEvent`] messages remain available to gameplay readers, including
/// `Begin`, `Live`, `Cancel`, and actions unrelated to any binding.
pub trait UiBindingAppExt {
    fn bind_ui_resource<R: Resource<Mutability = Mutable> + UiBindable>(
        &mut self,
        ui: UiId,
        prefix: &str,
    ) -> Result<&mut Self, PluginError>;

    fn bind_ui_component<C: Component<Mutability = Mutable> + UiBindable>(
        &mut self,
        ui: UiId,
        entity: Entity,
        prefix: &str,
    ) -> Result<&mut Self, PluginError>;
}

impl UiBindingAppExt for App {
    fn bind_ui_resource<R: Resource<Mutability = Mutable> + UiBindable>(
        &mut self,
        ui: UiId,
        prefix: &str,
    ) -> Result<&mut Self, PluginError> {
        let fields = binding_fields(prefix, R::FIELDS)?;
        let projection_fields = Arc::clone(&fields);
        let project = move |host: Option<NonSendMut<Ui>>, source: Option<Res<R>>| {
            if let Some(source) = source.filter(DetectChanges::is_changed) {
                publish(host, ui, &projection_fields, &*source);
            }
        };
        install(self, ui, fields, project, |world, field, value| {
            if let Some(source) = world.get_resource_mut::<R>() {
                apply(source, field, value);
            }
        })
    }

    fn bind_ui_component<C: Component<Mutability = Mutable> + UiBindable>(
        &mut self,
        ui: UiId,
        entity: Entity,
        prefix: &str,
    ) -> Result<&mut Self, PluginError> {
        let fields = binding_fields(prefix, C::FIELDS)?;
        let projection_fields = Arc::clone(&fields);
        let project = move |host: Option<NonSendMut<Ui>>, sources: Query<Ref<C>>| {
            if let Ok(source) = sources.get(entity)
                && source.is_changed()
            {
                publish(host, ui, &projection_fields, &*source);
            }
        };
        install(self, ui, fields, project, move |world, field, value| {
            if let Some(source) = world.get_mut::<C>(entity) {
                apply(source, field, value);
            }
        })
    }
}

struct Field {
    path: Arc<str>,
    relative: &'static str,
}

type Edit = dyn Fn(&mut World, &str, &UiValue) + Send + Sync;

struct BoundEdit {
    relative: &'static str,
    edit: Arc<Edit>,
}

#[derive(Default, Resource)]
struct Bindings {
    documents: HashMap<UiId, HashMap<Arc<str>, BoundEdit>>,
    // First and FrameIntent share a cursor because a full frame runs both schedules.
    cursor: MessageCursor<UiActionEvent>,
}

fn binding_fields(prefix: &str, names: &[&'static str]) -> Result<Arc<[Field]>, PluginError> {
    let has_empty_segment = |path: &str| path.split('.').any(str::is_empty);
    if !prefix.is_empty() && has_empty_segment(prefix) {
        return Err(binding_error(format!(
            "invalid UI binding prefix {prefix:?}"
        )));
    }
    let mut fields = Vec::<Field>::with_capacity(names.len());
    for &relative in names {
        if has_empty_segment(relative) || fields.iter().any(|field| field.relative == relative) {
            return Err(binding_error(format!(
                "invalid or repeated UI binding field {relative:?}"
            )));
        }
        let path = if prefix.is_empty() {
            Arc::from(relative)
        } else {
            Arc::from(format!("{prefix}.{relative}"))
        };
        fields.push(Field { path, relative });
    }
    Ok(fields.into())
}

fn binding_error(message: String) -> PluginError {
    PluginError::SetupFailed {
        plugin: UI_PLUGIN_ID,
        message,
    }
}

fn install<M>(
    app: &mut App,
    ui: UiId,
    fields: Arc<[Field]>,
    project: impl IntoScheduleConfigs<ScheduleSystem, M> + Clone,
    edit: impl Fn(&mut World, &str, &UiValue) + Send + Sync + 'static,
) -> Result<&mut App, PluginError> {
    if let Some(document) = app
        .world()
        .get_resource::<Bindings>()
        .and_then(|state| state.documents.get(&ui))
        && let Some(field) = fields
            .iter()
            .find(|field| document.contains_key(&field.path))
    {
        return Err(binding_error(format!(
            "UI path {:?} already has a binding in {ui:?}",
            field.path
        )));
    }
    app.add_message::<UiActionEvent>()?;
    if !app.world().contains_resource::<Bindings>() {
        app.init_resource::<Bindings>()?
            .add_systems(
                CoreStage::First,
                apply_commits.after(InputSet::RouteWorldUi),
            )?
            .add_systems(
                FrameIntent,
                apply_commits
                    .after(InputSet::RouteWorldUi)
                    .in_set(FrameIntentSet::Prepare),
            )?;
    }
    app.add_systems(CoreStage::Extract, project.clone().in_set(UiBindingSet))?
        .add_systems(
            FrameCleanup,
            project
                .in_set(FrameCleanupSet::Prepare)
                .run_if(is_exact_step),
        )?;

    let edit: Arc<Edit> = Arc::new(edit);
    let mut state = app.world_mut()?.resource_mut::<Bindings>();
    state
        .documents
        .entry(ui)
        .or_default()
        .extend(fields.iter().map(|field| {
            (
                Arc::clone(&field.path),
                BoundEdit {
                    relative: field.relative,
                    edit: Arc::clone(&edit),
                },
            )
        }));
    Ok(app)
}

fn is_exact_step(time: Res<RealTime>, start: Option<Res<FrameExecutionStart>>) -> bool {
    start.is_none_or(|start| start.frame() != time.frame)
}

fn publish<T: UiBindable>(host: Option<NonSendMut<Ui>>, ui: UiId, fields: &[Field], source: &T) {
    let Some(mut host) = host else {
        return;
    };
    let Some(mut document) = host.document_mut(ui) else {
        return;
    };
    publish_fields(document.data_mut(), fields, source);
}

fn publish_fields<T: UiBindable>(store: &mut DataStore, fields: &[Field], source: &T) {
    for field in fields {
        let path = store.path(&field.path);
        if store.is_host_source(path) {
            store.set(path, source.ui_field(field.relative).unwrap_or_default());
        }
    }
}

fn apply_commits(
    mut bindings: ResMut<Bindings>,
    messages: Res<Messages<UiActionEvent>>,
    host: Option<NonSend<Ui>>,
    mut commands: Commands,
) {
    let Bindings { documents, cursor } = &mut *bindings;
    for event in cursor.read(&messages) {
        let UiAction::SetPath {
            path,
            value,
            phase: EditPhase::Commit,
            ..
        } = &event.action
        else {
            continue;
        };
        let Some(fields) = documents.get(&event.ui) else {
            continue;
        };
        let Some(document) = host.as_ref().and_then(|host| host.document(event.ui)) else {
            continue;
        };
        let store = document.data();
        if !store.is_host_source(*path) {
            continue;
        }
        let Some(binding) = store.resolve_path(*path).and_then(|name| fields.get(name)) else {
            continue;
        };
        let edit = Arc::clone(&binding.edit);
        let relative = binding.relative;
        let value = value.clone();
        commands.queue(move |world: &mut World| edit(world, relative, &value));
    }
}

fn apply<T: UiBindable>(mut source: Mut<T>, field: &str, value: &UiValue) {
    if source.bypass_change_detection().set_ui_field(field, value) {
        source.set_changed();
    }
}

#[cfg(test)]
mod tests;
