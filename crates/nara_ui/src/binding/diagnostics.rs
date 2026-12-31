use super::ecs::Bindings;
use crate::{Ui, UiId};
use nara_app::{App, CoreStage, FrameCleanup, FrameCleanupSet, PluginError};
use nara_ecs::{IntoScheduleConfigs, NonSend, ResMut, Resource};
use std::collections::{BTreeMap, BTreeSet};

/// Contract for values supplied manually and actions consumed through `UiActionEvent`.
/// Typed ECS binding fields are registered automatically.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UiDataSource {
    pub paths: BTreeSet<String>,
    pub actions: BTreeSet<String>,
}
impl UiDataSource {
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.paths.insert(path.into());
        self
    }
    pub fn with_action(mut self, name: impl Into<String>) -> Self {
        self.actions.insert(name.into());
        self
    }
}
impl Ui {
    pub fn set_data_source(&mut self, id: UiId, source: UiDataSource) -> bool {
        let mut surfaces = self.surfaces.borrow_mut();
        let Some(surface) = surfaces.get_mut(&id) else {
            return false;
        };
        if surface.source_contract != source {
            surface.source_contract = source;
            surface.contract_revision = surface.contract_revision.wrapping_add(1);
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UiBindingIssue {
    MissingState,
    MissingSource,
    MissingAction,
    UndeclaredBinding,
}
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct UiBindingDiagnostic {
    pub ui: UiId,
    pub path: String,
    pub issue: UiBindingIssue,
}
/// Current findings, replaced only when the set changes. Contains no field values.
#[derive(Default, Resource)]
pub struct UiBindingDiagnostics {
    pub revision: u64,
    pub entries: Vec<UiBindingDiagnostic>,
}

#[derive(Default, Resource)]
struct Checked(BTreeMap<UiId, CheckedDocument>);
struct CheckedDocument {
    key: (u64, u64, usize),
    entries: Vec<UiBindingDiagnostic>,
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<UiBindingDiagnostics>()?
        .init_resource::<Checked>()?
        .add_systems(
            CoreStage::Extract,
            validate
                .after(super::UiBindingSet)
                .after(crate::mounted_asset::patch_bundles),
        )?
        .add_systems(
            FrameCleanup,
            validate
                .in_set(FrameCleanupSet::Prepare)
                .after(super::UiBindingSet)
                .run_if(super::ecs::needs_cleanup_projection),
        )?;
    Ok(())
}

fn validate(
    host: NonSend<Ui>,
    bindings: Option<ResMut<Bindings>>,
    overlays: nara_ecs::Query<
        &crate::UiOverlay,
        nara_ecs::bevy_ecs::query::Allow<nara_ecs::Disabled>,
    >,
    mut checked: ResMut<Checked>,
    mut output: ResMut<UiBindingDiagnostics>,
) {
    #[cfg(feature = "wgpu")]
    host.gpu_contract_changed.set(false);
    let mut surfaces = host.surfaces.borrow_mut();
    let mut changed = checked.0.len() != surfaces.len();
    for (&ui, surface) in surfaces.iter_mut() {
        let fields = bindings.as_ref().and_then(|b| b.documents.get(&ui));
        let hud = bindings.as_ref().and_then(|b| b.hud.get(&ui));
        // Typed bindings are append-only until their UI is retired.
        let key = (
            surface.document.contract_revision(),
            surface.contract_revision,
            fields.map_or(0, |fields| fields.len()) + hud.map_or(0, Vec::len),
        );
        if checked.0.get(&ui).is_some_and(|c| c.key == key) {
            continue;
        }
        changed = true;
        let mut entries = Vec::new();
        let declared = surface.document.host_contract();
        let source = &surface.source_contract;
        let mut push = |path: &str, issue| {
            entries.push(UiBindingDiagnostic {
                ui,
                path: path.to_owned(),
                issue,
            })
        };
        for path in &declared.paths {
            if !source.paths.contains(path)
                && !hud.is_some_and(|rows| rows.iter().any(|row| row.path == *path))
                && !fields.is_some_and(|fields| fields.contains_key(path.as_str()))
            {
                push(path, UiBindingIssue::MissingState);
            }
        }
        for path in &surface.missing_sources {
            push(path, UiBindingIssue::MissingSource);
        }
        for name in declared.actions.difference(&source.actions) {
            push(name, UiBindingIssue::MissingAction);
        }
        for path in fields
            .into_iter()
            .flat_map(|fields| fields.keys().map(AsRef::<str>::as_ref))
            .chain(
                hud.into_iter()
                    .flatten()
                    .map(|binding| binding.path.as_str()),
            )
        {
            if !declared.paths.contains(path) {
                push(path, UiBindingIssue::UndeclaredBinding);
            }
        }
        entries.sort_unstable();
        let doc = &mut surface.document;
        let node_id = doc.tree().semantics_id(doc.root());
        doc.inner.observation.diagnostic_revision = crate::collection::identity();
        doc.inner.observation.diagnostic_total = entries.len();
        doc.inner.observation.diagnostics = entries
            .iter()
            .take(crate::causality::CAPTURE_LIMIT)
            .map(|e| crate::UiBindingDiagnosticSummary {
                node_id,
                code: match e.issue {
                    UiBindingIssue::MissingAction | UiBindingIssue::MissingState => {
                        crate::UiBindingDiagnosticCode::MissingTarget
                    }
                    _ => crate::UiBindingDiagnosticCode::BindingUnresolved,
                },
            })
            .collect();
        checked.0.insert(ui, CheckedDocument { key, entries });
    }
    if changed {
        let count = checked.0.len();
        checked.0.retain(|id, _| surfaces.contains_key(id));
        drop(surfaces);
        // Exact steps can retire world surfaces after FrameIntent has already pruned.
        if count != checked.0.len()
            && let Some(mut bindings) = bindings
        {
            bindings.prune(&host, &overlays);
        }
        let entries: Vec<_> = checked
            .0
            .values()
            .flat_map(|c| c.entries.iter().cloned())
            .collect();
        if entries != output.entries {
            output.entries = entries;
            output.revision = output.revision.wrapping_add(1);
        }
    }
}
