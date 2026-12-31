use std::{
    any::TypeId,
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use fret_core::{EditSession, PathId, layout::Length};
use fret_data::{DataStore, PathOrigin};
use nara_app::{
    App, CoreStage, FrameCleanup, FrameCleanupSet, FrameExecutionStart, FrameIntent,
    FrameIntentSet, PluginError, RealTime,
};
use nara_core::WindowId;
use nara_ecs::{
    Component, DetectChanges, Entity, IntoScheduleConfigs, NonSendMut, Query, Ref, Res, ResMut,
    Resource, SystemSet, World,
    bevy_ecs::{
        self,
        component::Mutable,
        message::{Message, MessageCursor, MessageWriter},
        query::Allow,
        system::ScheduleSystem,
    },
};
use nara_input::InputSet;
use nara_render_core::RenderTarget;

use super::{
    CommitOrigins, TransactionId, UiBindable, UiBindingResult, UiCommit, UiCommitError, UiValue,
    dispatch::{EditBaseline, EditControl, apply, apply_commits},
    live::{LiveEdits, UiLivePreviewMode, UiTransactionOutcome, flush_live_edits},
};
use crate::{UI_PLUGIN_ID, Ui, UiActionEvent, UiId};

/// Emitted when projecting an ECS host field into a Fret [`DataStore`] is rejected
/// (for example due to an incompatible value type or read-only/untyped host path).
#[derive(Debug, Clone, PartialEq, Eq, Message)]
pub struct UiProjectionRejection {
    pub ui: UiId,
    pub path: String,
    pub value_kind: &'static str,
}

/// Projects changed ECS values in [`CoreStage::Extract`], before Fret prepares the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct UiBindingSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
struct BindingProjectionSet(usize);

/// Installs bindings to a specific mounted UI during [`App`] configuration.
///
/// Use an empty prefix for fields at the document root. Each host path in a document has one
/// binding. ECS projects to host paths, including read-only externs. Fret owns local paths and
/// tokens. A missing source suspends projection and edits until it is available again.
///
/// The built-in binding applies independent commits to ECS in message order before simulation.
/// It accepts absolute values and vector channel deltas with a matching `Begin`. Projected row
/// writes replace the declared list field with its updated value.
/// Read [`UiBindingResult`] for commit outcomes and use [`UiCommitBatch`](super::UiCommitBatch)
/// for atomic host edits.
/// All [`UiActionEvent`] messages remain available to gameplay readers.
pub trait UiBindingAppExt {
    /// Publish projected rows for the surface's target and replace its stock HUD.
    /// The extern must use the wire order of [crate::ProjectedWorldHud::overlay_rows].
    fn bind_world_hud(
        &mut self,
        ui: UiId,
        path: impl Into<String>,
    ) -> Result<&mut Self, PluginError>;

    /// Claim the entire target, publishing only views owned by this camera.
    fn bind_world_hud_for_camera(
        &mut self,
        ui: UiId,
        path: impl Into<String>,
        camera: Entity,
    ) -> Result<&mut Self, PluginError>;

    fn bind_ui_resource<R: Resource<Mutability = Mutable> + UiBindable>(
        &mut self,
        ui: UiId,
        prefix: &str,
    ) -> Result<&mut Self, PluginError> {
        self.bind_ui_resource_with_mode::<R>(ui, prefix, UiLivePreviewMode::CommitOnly)
    }

    fn bind_ui_resource_with_mode<R: Resource<Mutability = Mutable> + UiBindable>(
        &mut self,
        ui: UiId,
        prefix: &str,
        mode: UiLivePreviewMode,
    ) -> Result<&mut Self, PluginError>;

    fn bind_ui_component<C: Component<Mutability = Mutable> + UiBindable>(
        &mut self,
        ui: UiId,
        entity: Entity,
        prefix: &str,
    ) -> Result<&mut Self, PluginError> {
        self.bind_ui_component_with_mode::<C>(ui, entity, prefix, UiLivePreviewMode::CommitOnly)
    }

    fn bind_ui_component_with_mode<C: Component<Mutability = Mutable> + UiBindable>(
        &mut self,
        ui: UiId,
        entity: Entity,
        prefix: &str,
        mode: UiLivePreviewMode,
    ) -> Result<&mut Self, PluginError>;
}

impl UiBindingAppExt for App {
    fn bind_world_hud(
        &mut self,
        ui: UiId,
        path: impl Into<String>,
    ) -> Result<&mut Self, PluginError> {
        bind_hud(self, ui, path.into(), None)
    }

    fn bind_world_hud_for_camera(
        &mut self,
        ui: UiId,
        path: impl Into<String>,
        camera: Entity,
    ) -> Result<&mut Self, PluginError> {
        bind_hud(self, ui, path.into(), Some(camera))
    }

    fn bind_ui_resource_with_mode<R: Resource<Mutability = Mutable> + UiBindable>(
        &mut self,
        ui: UiId,
        prefix: &str,
        mode: UiLivePreviewMode,
    ) -> Result<&mut Self, PluginError> {
        let fields = binding_fields(prefix, R::ui_fields())?;
        install(
            self,
            ui,
            fields,
            TypeId::of::<R>(),
            project_resources::<R>,
            BoundSource {
                mode,
                type_id: TypeId::of::<R>(),
                target: BindingSource::Resource,
                edit: |world, _, field, commit, baseline| {
                    apply(
                        world
                            .get_resource_mut::<R>()
                            .ok_or(UiCommitError::MissingSource)?,
                        field,
                        commit,
                        baseline,
                    )
                },
                read: |world, _, field| world.get_resource::<R>()?.ui_field(field),
                read_captured: |world, _, field| world.get_resource::<R>()?.ui_field(field),
            },
        )
    }

    fn bind_ui_component_with_mode<C: Component<Mutability = Mutable> + UiBindable>(
        &mut self,
        ui: UiId,
        entity: Entity,
        prefix: &str,
        mode: UiLivePreviewMode,
    ) -> Result<&mut Self, PluginError> {
        let fields = binding_fields(prefix, C::ui_fields())?;
        install(
            self,
            ui,
            fields,
            TypeId::of::<C>(),
            project_components::<C>,
            BoundSource {
                mode,
                type_id: TypeId::of::<C>(),
                target: BindingSource::Component(entity),
                edit: |world, target, field, commit, baseline| {
                    apply(
                        world
                            .get_mut::<C>(target.ok_or(UiCommitError::MissingSource)?)
                            .ok_or(UiCommitError::MissingSource)?,
                        field,
                        commit,
                        baseline,
                    )
                },
                read_captured: |world, target, field| world.get::<C>(target?)?.ui_field(field),
                read: |world, target, field| {
                    world
                        .get::<C>(active_entity(world, target)?)?
                        .ui_field(field)
                },
            },
        )
    }
}

fn active_entity(world: &World, target: Option<Entity>) -> Option<Entity> {
    let target = target?;
    let entity = world.get_entity(target).ok()?;
    (!entity.contains::<bevy_ecs::entity_disabling::Disabled>()).then_some(target)
}

struct Field {
    path: Arc<str>,
    relative: Arc<str>,
}

type Edit = fn(
    &mut World,
    Option<Entity>,
    &str,
    &UiCommit,
    Option<&UiValue>,
) -> Result<bool, UiCommitError>;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum BindingKind {
    Resource,
    Component,
}

#[derive(Clone, Copy)]
pub(super) enum BindingSource {
    Resource,
    Component(Entity),
}

impl BindingSource {
    fn kind(self) -> BindingKind {
        match self {
            Self::Resource => BindingKind::Resource,
            Self::Component(_) => BindingKind::Component,
        }
    }

    pub(super) fn entity(self, host: &Ui, ui: UiId) -> Option<Entity> {
        match self {
            Self::Resource => None,
            Self::Component(initial) => host.bound_entity(ui).unwrap_or(Some(initial)),
        }
    }

    pub(super) fn generation(self, host: &Ui, ui: UiId) -> Option<u64> {
        (self.kind() == BindingKind::Component).then(|| host.binding_generation(ui))
    }
}

#[derive(Clone, Copy)]
pub(super) struct BoundSource {
    pub(super) mode: UiLivePreviewMode,
    pub(super) type_id: TypeId,
    pub(super) target: BindingSource,
    edit: Edit,
    pub(super) read: fn(&World, Option<Entity>, &str) -> Option<UiValue>,
    // Rollback must compare the captured entity even if it was disabled.
    pub(super) read_captured: fn(&World, Option<Entity>, &str) -> Option<UiValue>,
}

#[derive(Clone)]
pub(super) struct BoundEdit {
    pub(super) relative: Arc<str>,
    pub(super) source: BoundSource,
}

impl BoundEdit {
    pub(super) fn apply(
        &self,
        world: &mut World,
        entity: Option<Entity>,
        commit: &UiCommit,
        baseline: Option<&UiValue>,
    ) -> Result<bool, UiCommitError> {
        if self.source.target.kind() == BindingKind::Component
            && active_entity(world, entity).is_none()
        {
            return Err(UiCommitError::MissingSource);
        }
        (self.source.edit)(world, entity, &self.relative, commit, baseline)
    }

    pub(super) fn restore(
        &self,
        world: &mut World,
        entity: Option<Entity>,
        commit: &UiCommit,
    ) -> Result<bool, UiCommitError> {
        // A rollback uses the captured entity generation even if the entity is now disabled.
        (self.source.edit)(world, entity, &self.relative, commit, None)
    }
}

pub(super) type BindingType = (TypeId, BindingKind);

pub(super) struct Projection {
    pub(super) ui: UiId,
    fields: Arc<[Field]>,
    source: BindingSource,
    previous: Option<(Option<Entity>, bool)>,
    contract: u64,
}

#[derive(Default, Resource)]
pub(crate) struct Bindings {
    pub(super) hud: HashMap<UiId, Vec<HudBinding>>,
    pub(super) documents: HashMap<UiId, HashMap<Arc<str>, BoundEdit>>,
    pub(super) projected: HashMap<BindingType, Vec<Projection>>,
    pub(super) installed: HashSet<BindingType>,
    pub(super) sessions: HashMap<EditControl, EditSession<EditBaseline, ()>>,
    pub(super) retired: VecDeque<(EditControl, TransactionId)>,
    // First and FrameIntent share a cursor because a full frame runs both schedules.
    pub(super) cursor: MessageCursor<UiActionEvent>,
}

pub(super) struct HudBinding {
    pub(super) path: String,
    camera: Option<Entity>,
    previous: Option<HudRevision>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct HudRevision {
    document: u64,
    target: Option<RenderTarget>,
    primary: Option<WindowId>,
    generation: u64,
}

fn validate_hud_mode(mode: crate::UiSurfaceMode) -> Result<(), PluginError> {
    if matches!(mode, crate::UiSurfaceMode::WorldSpace3d { .. }) {
        return Err(binding_error(
            "World HUD bindings require ScreenOverlay or Offscreen. WorldSpace3d has no screen target.".into(),
        ));
    }
    Ok(())
}

fn bind_hud(
    app: &mut App,
    ui: UiId,
    path: String,
    camera: Option<Entity>,
) -> Result<&mut App, PluginError> {
    if let Some(mode) = app
        .world()
        .get_non_send::<Ui>()
        .and_then(|host| host.surface_mode(ui))
    {
        validate_hud_mode(mode)?;
    }
    let fields = binding_fields("", vec![Cow::Owned(path.clone())])?;
    prepare_binding(app, ui, &fields)?;
    app.world_mut()?
        .resource_mut::<Bindings>()
        .hud
        .entry(ui)
        .or_default()
        .push(HudBinding {
            path,
            camera,
            previous: None,
        });
    Ok(app)
}

fn bound(app: &App, ui: UiId, path: &str) -> bool {
    app.world().get_resource::<Bindings>().is_some_and(|state| {
        state
            .documents
            .get(&ui)
            .is_some_and(|doc| doc.contains_key(path))
            || state
                .hud
                .get(&ui)
                .is_some_and(|bindings| bindings.iter().any(|binding| binding.path == path))
    })
}

/// Validate an entire mount before registering any of its projection systems.
pub(crate) fn validate_mount<'a>(
    app: &App,
    ui: UiId,
    mode: crate::UiSurfaceMode,
    manual: &super::UiDataSource,
    sources: impl Iterator<Item = (&'a str, Option<Vec<Cow<'static, str>>>)>,
) -> Result<(), PluginError> {
    if matches!(mode, crate::UiSurfaceMode::WorldSpace3d { .. }) && mode.world_surface().is_none() {
        return Err(binding_error("invalid world panel geometry".into()));
    }
    if app
        .world()
        .get_resource::<Bindings>()
        .is_some_and(|b| b.hud.contains_key(&ui))
    {
        validate_hud_mode(mode)?;
    }
    let mut paths = HashSet::new();
    for path in &manual.paths {
        if path.split('.').any(str::is_empty) || bound(app, ui, path) {
            return Err(binding_error(format!(
                "invalid or conflicting UI path {path:?}"
            )));
        }
        paths.insert(Arc::<str>::from(path.as_str()));
    }
    for (prefix, names) in sources {
        let fields = match names {
            Some(names) => binding_fields(prefix, names)?,
            None => {
                validate_hud_mode(mode)?;
                binding_fields("", vec![Cow::Owned(prefix.to_owned())])?
            }
        };
        for field in fields.iter() {
            if bound(app, ui, &field.path) || !paths.insert(Arc::clone(&field.path)) {
                return Err(binding_error(format!(
                    "UI path {:?} already has a binding in {ui:?}",
                    field.path
                )));
            }
        }
    }
    Ok(())
}

fn binding_fields(
    prefix: &str,
    names: Vec<Cow<'static, str>>,
) -> Result<Arc<[Field]>, PluginError> {
    let has_empty_segment = |path: &str| path.split('.').any(str::is_empty);
    if !prefix.is_empty() && has_empty_segment(prefix) {
        return Err(binding_error(format!(
            "invalid UI binding prefix {prefix:?}"
        )));
    }
    let mut fields = Vec::<Field>::with_capacity(names.len());
    for relative in names {
        let relative = relative.as_ref();
        if has_empty_segment(relative)
            || fields
                .iter()
                .any(|field| field.relative.as_ref() == relative)
        {
            return Err(binding_error(format!(
                "invalid or repeated UI binding field {relative:?}"
            )));
        }
        let relative: Arc<str> = Arc::from(relative);
        let path = if prefix.is_empty() {
            Arc::clone(&relative)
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

fn prepare_binding(app: &mut App, ui: UiId, fields: &[Field]) -> Result<(), PluginError> {
    if let Some(host) = app.world().get_non_send::<Ui>()
        && let Some(surface) = host.surfaces.borrow().get(&ui)
        && let Some(field) = fields
            .iter()
            .find(|f| surface.source_contract.paths.contains(f.path.as_ref()))
    {
        return Err(binding_error(format!(
            "UI path {:?} already has a manual binding",
            field.path
        )));
    }
    if let Some(field) = fields.iter().find(|field| bound(app, ui, &field.path)) {
        return Err(binding_error(format!(
            "UI path {:?} already has a binding in {ui:?}",
            field.path
        )));
    }
    app.add_message::<UiActionEvent>()?
        .add_message::<UiBindingResult>()?
        .add_message::<UiProjectionRejection>()?;
    if !app.world().contains_resource::<Bindings>() {
        app.init_resource::<Bindings>()?
            .init_resource::<CommitOrigins>()?
            .add_systems(
                CoreStage::First,
                apply_commits.after(InputSet::RouteWorldUi),
            )?
            .add_systems(
                FrameIntent,
                (apply_commits, flush_live_edits)
                    .chain()
                    .after(InputSet::RouteWorldUi)
                    .in_set(FrameIntentSet::Prepare),
            )?;
    }
    Ok(())
}

fn install<M>(
    app: &mut App,
    ui: UiId,
    fields: Arc<[Field]>,
    type_id: TypeId,
    project: impl IntoScheduleConfigs<ScheduleSystem, M> + Clone,
    source: BoundSource,
) -> Result<&mut App, PluginError> {
    prepare_binding(app, ui, &fields)?;
    if source.mode == UiLivePreviewMode::Live && !app.world().contains_resource::<LiveEdits>() {
        app.init_resource::<LiveEdits>()?
            .add_message::<UiTransactionOutcome>()?;
    }
    let binding_type = (type_id, source.target.kind());
    let installed = &app.world().resource::<Bindings>().installed;
    if !installed.contains(&binding_type) {
        let index = installed.len();
        let set = BindingProjectionSet(index);
        let mut extract = project.clone().in_set(UiBindingSet).in_set(set);
        let mut cleanup = project
            .in_set(UiBindingSet)
            .in_set(FrameCleanupSet::Prepare)
            .in_set(set)
            .run_if(needs_cleanup_projection);
        if let Some(previous) = index.checked_sub(1).map(BindingProjectionSet) {
            extract = extract.after(previous);
            cleanup = cleanup.after(previous);
        }
        app.add_systems(CoreStage::Extract, extract)?
            .add_systems(FrameCleanup, cleanup)?;
    }

    let mut state = app.world_mut()?.resource_mut::<Bindings>();
    state.installed.insert(binding_type);
    state
        .documents
        .entry(ui)
        .or_default()
        .extend(fields.iter().map(|field| {
            (
                Arc::clone(&field.path),
                BoundEdit {
                    relative: Arc::clone(&field.relative),
                    source,
                },
            )
        }));
    state
        .projected
        .entry(binding_type)
        .or_default()
        .push(Projection {
            ui,
            fields,
            source: source.target,
            previous: None,
            contract: 0,
        });
    Ok(app)
}

pub(crate) fn is_exact_step(time: Res<RealTime>, start: Option<Res<FrameExecutionStart>>) -> bool {
    start.is_none_or(|start| start.frame() != time.frame)
}

pub(crate) fn needs_cleanup_projection(
    time: Res<RealTime>,
    start: Option<Res<FrameExecutionStart>>,
    #[cfg(feature = "wgpu")] host: Option<nara_ecs::NonSend<Ui>>,
) -> bool {
    #[cfg(feature = "wgpu")]
    if host.is_some_and(|host| host.gpu_contract_changed.get()) {
        return true;
    }
    is_exact_step(time, start)
}

fn project_resources<R: Resource + UiBindable>(
    host: Option<NonSendMut<Ui>>,
    source: Option<Res<R>>,
    mut bindings: ResMut<Bindings>,
    mut rejections: MessageWriter<UiProjectionRejection>,
) {
    let (Some(host), Some(projections)) = (
        host,
        bindings
            .projected
            .get_mut(&(TypeId::of::<R>(), BindingKind::Resource)),
    ) else {
        return;
    };
    for projection in projections {
        let present = source.is_some();
        if let Some(surface) = host.surfaces.borrow_mut().get_mut(&projection.ui)
            && (projection.previous != Some((None, present))
                || source.as_ref().is_some_and(DetectChanges::is_changed)
                || projection.contract != surface.document.contract_revision())
        {
            if projection.previous != Some((None, present)) {
                for field in projection.fields.iter() {
                    if present {
                        surface.missing_sources.remove(&field.path);
                    } else {
                        surface.missing_sources.insert(field.path.clone());
                    }
                }
                surface.contract_revision = surface.contract_revision.wrapping_add(1);
            }
            let document = &mut surface.document;
            projection.contract = document.contract_revision();
            publish_fields(
                projection.ui,
                document.data_mut(),
                &projection.fields,
                source.as_deref(),
                &mut rejections,
            );
            projection.previous = Some((None, present));
        }
    }
}

fn project_components<C: Component + UiBindable>(
    host: Option<NonSendMut<Ui>>,
    sources: Query<Ref<C>>,
    mut bindings: ResMut<Bindings>,
    mut rejections: MessageWriter<UiProjectionRejection>,
) {
    let (Some(mut host), Some(projections)) = (
        host,
        bindings
            .projected
            .get_mut(&(TypeId::of::<C>(), BindingKind::Component)),
    ) else {
        return;
    };
    for projection in projections {
        let target = projection.source.entity(&host, projection.ui);
        let source = target.and_then(|target| sources.get(target).ok());
        let current = (target, source.is_some());
        let changed = projection.previous != Some(current)
            || source.as_ref().is_some_and(DetectChanges::is_changed);
        if (source.is_some()
            || host.bound_entity(projection.ui).is_some()
            || projection.previous.is_some_and(|(_, present)| present))
            && let Some(mut document) = host.document_mut(projection.ui)
            && (changed || projection.contract != document.contract_revision())
        {
            projection.contract = document.contract_revision();
            publish_fields(
                projection.ui,
                document.data_mut(),
                &projection.fields,
                source.as_deref(),
                &mut rejections,
            );
            projection.previous = Some(current);
        }
    }
}

fn publish_fields<T: UiBindable>(
    ui: UiId,
    store: &mut DataStore,
    fields: &[Field],
    source: Option<&T>,
    rejections: &mut MessageWriter<UiProjectionRejection>,
) {
    for field in fields {
        let path = store.path(&field.path);
        if store.origin(path) == Some(PathOrigin::Host)
            && store.privacy(path) == Some(fret_data::PathPrivacy::Public)
        {
            let value = source.and_then(|source| source.ui_field(&field.relative));
            if let Some(value_kind) = publish_value(store, path, value) {
                tracing::warn!(
                    ui = ?ui,
                    path = %field.path,
                    value_kind,
                    "UI host projection rejected by Fret data store"
                );
                rejections.write(UiProjectionRejection {
                    ui,
                    path: field.path.to_string(),
                    value_kind,
                });
            }
        }
    }
}

fn ui_value_kind(value: &UiValue) -> &'static str {
    match value {
        UiValue::Null => "null",
        UiValue::Bool(_) => "bool",
        UiValue::I64(_) => "i64",
        UiValue::U64(_) => "u64",
        UiValue::F64(_) => "f64",
        UiValue::Vec2(_) => "vec2",
        UiValue::Vec3(_) => "vec3",
        UiValue::Vec4(_) => "vec4",
        UiValue::Color(_) => "color",
        UiValue::Length(_) => "length",
        UiValue::Str(_) => "str",
        UiValue::Texture(_) => "texture",
        UiValue::List(_) => "list",
        UiValue::Object(_) => "object",
    }
}

pub(super) fn publish_value(
    store: &mut DataStore,
    path: PathId,
    value: Option<UiValue>,
) -> Option<&'static str> {
    if let Some(value) = value {
        let kind = ui_value_kind(&value);
        if !store.set(path, value) {
            return Some(kind);
        }
    } else if !store.set(path, UiValue::Null)
        && let Some(current) = store.get(path)
    {
        let empty = match current {
            UiValue::Null => return None,
            UiValue::Bool(_) => UiValue::Bool(false),
            UiValue::I64(_) => UiValue::I64(0),
            UiValue::U64(_) => UiValue::U64(0),
            UiValue::F64(_) => UiValue::F64(0.0),
            UiValue::Vec2(_) => UiValue::Vec2([0.0; 2]),
            UiValue::Vec3(_) => UiValue::Vec3([0.0; 3]),
            UiValue::Vec4(_) => UiValue::Vec4([0.0; 4]),
            UiValue::Color(_) => UiValue::Color(fret_render::Color::TRANSPARENT),
            UiValue::Length(_) => UiValue::Length(Length::Px(0.0)),
            UiValue::Str(_) => UiValue::Str("".into()),
            UiValue::Texture(_) => UiValue::Texture(fret_render::TextureId(0)),
            UiValue::List(_) => UiValue::List(Arc::from([])),
            UiValue::Object(_) => UiValue::Object(Arc::default()),
        };
        if !store.set(path, empty) {
            return Some("null");
        }
    }
    None
}

pub(crate) fn project_world_hud(
    hud: Res<crate::ProjectedWorldHud>,
    primary: Option<Res<nara_window::PrimaryWindowId>>,
    (config, mut stock): (
        Res<crate::WorldHudOverlayConfig>,
        ResMut<crate::world_hud::StockWorldHudOverlays>,
    ),
    (mut targets, overlays): (
        nara_ecs::Local<Vec<RenderTarget>>,
        Query<&crate::UiOverlay, Allow<nara_ecs::Disabled>>,
    ),
    mut ui: NonSendMut<Ui>,
    mut bindings: Option<ResMut<Bindings>>,
    mut rejections: MessageWriter<UiProjectionRejection>,
) {
    use crate::surface::resolve_target;
    let primary = primary.map(|id| id.0);
    targets.clear();
    if config.mode == crate::WorldHudOverlayMode::Auto {
        for run in hud.items().chunk_by(|a, b| a.view == b.view) {
            let target = resolve_target(run[0].target, primary);
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
    }
    if let Some(state) = bindings
        .as_deref_mut()
        .filter(|state| !state.hud.is_empty())
    {
        // Asset-backed overlays own their target even before a document is ready.
        if !targets.is_empty() {
            for overlay in &overlays {
                if matches!(overlay.status(), crate::UiOverlayStatus::Pending)
                    && state.hud.contains_key(&overlay.id())
                {
                    let target = resolve_target(overlay.target, primary);
                    targets.retain(|&other| other != target);
                }
            }
        }
        let mut surfaces = ui.surfaces.borrow_mut();
        for (&id, fields) in &mut state.hud {
            let Some(surface) = surfaces.get_mut(&id) else {
                continue;
            };
            let target = surface.mode.overlay_target(primary);
            if let Some(target) = target {
                targets.retain(|&other| other != target);
            }
            let document = &mut surface.document;
            // A world panel has no target. Clear once per document on transition,
            // independent of subsequent changes to projected markers or DPI.
            let revision = HudRevision {
                document: document.contract_revision(),
                target,
                primary: target.and(primary),
                generation: target.map_or(0, |_| hud.generation()),
            };
            for field in fields {
                if field.previous == Some(revision) {
                    continue;
                }
                field.previous = Some(revision);
                let store = document.data_mut();
                let path = store.path(&field.path);
                if store.origin(path) == Some(PathOrigin::Host)
                    && store.privacy(path) == Some(fret_data::PathPrivacy::Public)
                    && !crate::world_hud::set_rows(
                        store,
                        path,
                        match target {
                            Some(target) => hud.target_rows(target, primary, field.camera),
                            None => UiValue::List(Arc::from([])),
                        },
                    )
                {
                    rejections.write(UiProjectionRejection {
                        ui: id,
                        path: field.path.clone(),
                        value_kind: "list",
                    });
                }
            }
        }
    }
    if (!targets.is_empty() || !stock.is_empty())
        && let Err(error) = stock.sync(&mut ui, &targets, &hud, primary, config.order)
    {
        tracing::error!(%error, "Could not mount the built-in world HUD");
    }
}
