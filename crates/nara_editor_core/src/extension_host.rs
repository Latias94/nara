//! Workspace tools live independently of document schemas and edit history.
use std::{collections::BTreeMap, sync::Arc};

use nara_core::{DocumentId, EntityUuid, vfs::VfsPath};
use nara_reflect::{ComponentFieldPath, ComponentTypeId};

use crate::{
    DocumentStamp, DocumentWorkspaceEdit, EditorCommand, EditorError, EditorExtensionBundle,
    EditorExtensionError, EditorExtensionId, EditorSession, ExtensionCatalog,
};

#[derive(Clone, Debug, Default)]
pub struct ExtensionInput {
    pub asset: Option<VfsPath>,
}

pub type ExtensionCommandHandler = Arc<
    dyn Fn(&EditorSession, &ExtensionInput) -> Result<Vec<EditorCommand>, String> + Send + Sync,
>;
pub type ExtensionAvailability = Arc<dyn Fn(&EditorSession, &ExtensionInput) -> bool + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtensionEditGrant {
    ReadOnly,
    FieldWriteSelected {
        component: ComponentTypeId,
        path: ComponentFieldPath,
    },
    DocumentBatch,
}

#[derive(Clone)]
pub struct ExtensionCommandBinding {
    pub id: EditorExtensionId,
    pub handler: ExtensionCommandHandler,
    pub available: Option<ExtensionAvailability>,
    pub grant: ExtensionEditGrant,
}

pub struct ExtensionContribution {
    pub owner: String,
    pub bundle: EditorExtensionBundle,
    pub commands: Vec<ExtensionCommandBinding>,
    pub inspector_fields: Vec<crate::InspectorFieldExtension>,
}

#[derive(Clone, Debug)]
pub struct ExtensionInstallationLease {
    owner: String,
    instance: Arc<()>,
}

#[derive(Debug, thiserror::Error)]
pub enum ExtensionHostError {
    #[error(transparent)]
    Descriptor(#[from] EditorExtensionError),
    #[error("Invalid or overlapping extension namespace {0}")]
    Namespace(String),
    #[error("Invalid descriptor or missing binding for {0:?}")]
    InvalidDescriptor(EditorExtensionId),
    #[error("Extension command is unavailable")]
    Unavailable,
    #[error("Extension command failed: {0}")]
    Handler(String),
    #[error("Edit exceeds the extension grant or targets an unavailable entity")]
    Denied,
    #[error("Extension installation, document or selection changed")]
    Stale,
    #[error(transparent)]
    Edit(#[from] EditorError),
}

#[derive(Debug)]
pub struct ExtensionProposal {
    lease: ExtensionInstallationLease,
    stamp: DocumentStamp,
    selection: Vec<EntityUuid>,
    targets: Vec<EntityUuid>,
    commands: Vec<EditorCommand>,
    command_id: EditorExtensionId,
    input: ExtensionInput,
}

#[derive(Default)]
pub struct ExtensionHost {
    catalog: ExtensionCatalog,
    owners: BTreeMap<String, Arc<()>>,
}

impl ExtensionCatalog {
    pub fn command(&self, id: &EditorExtensionId) -> Option<&ExtensionCommandBinding> {
        self.commands.get(self.target(id).unwrap_or(id))
    }

    fn validate(&self, prefix: &str) -> Result<(), ExtensionHostError> {
        for id in self.ids().chain(self.commands.keys()) {
            if !id.as_str().starts_with(prefix) {
                return Err(ExtensionHostError::Namespace(id.as_str().into()));
            }
        }
        for id in self.ids() {
            if self.commands.contains_key(id) {
                return Err(EditorExtensionError::DuplicateId(id.clone()).into());
            }
            if let Some(target) = self.target(id)
                && (!target.as_str().starts_with(prefix) || !self.commands.contains_key(target))
            {
                return Err(ExtensionHostError::InvalidDescriptor(id.clone()));
            }
        }
        for panel in self.panels() {
            if panel.title.trim().is_empty()
                || panel
                    .blueprint_asset
                    .as_ref()
                    .is_some_and(|path| VfsPath::new(path).is_err())
            {
                return Err(ExtensionHostError::InvalidDescriptor(panel.id.clone()));
            }
        }
        for item in self.validation_commands() {
            if item.label.trim().is_empty() {
                return Err(ExtensionHostError::InvalidDescriptor(item.id.clone()));
            }
        }
        for action in self.asset_actions() {
            if action.label.trim().is_empty()
                || action.extensions.iter().any(|ext| {
                    let ext = ext.trim_start_matches('.');
                    ext.is_empty() || ext.contains(['/', '\\']) || ext.contains(char::is_whitespace)
                })
            {
                return Err(ExtensionHostError::InvalidDescriptor(action.id.clone()));
            }
        }
        Ok(())
    }
}

impl ExtensionHost {
    pub fn catalog(&self) -> &ExtensionCatalog {
        &self.catalog
    }

    pub fn owner(&self, id: &EditorExtensionId) -> Option<&str> {
        self.owners
            .keys()
            .find(|owner| {
                id.as_str()
                    .strip_prefix(owner.as_str())
                    .is_some_and(|tail| tail.starts_with('.'))
            })
            .map(String::as_str)
    }

    pub fn install(
        &mut self,
        contribution: ExtensionContribution,
    ) -> Result<ExtensionInstallationLease, ExtensionHostError> {
        let ExtensionContribution {
            owner,
            bundle,
            commands,
            inspector_fields,
        } = contribution;
        let prefix = format!("{owner}.");
        EditorExtensionId::new(format!("{prefix}tool"))?;
        if self
            .owners
            .keys()
            .any(|other| other.starts_with(&prefix) || owner.starts_with(&format!("{other}.")))
        {
            return Err(ExtensionHostError::Namespace(owner));
        }
        let mut staged = ExtensionCatalog::default();
        staged.insert_bundle(bundle)?;
        for binding in commands {
            if let Some(previous) = staged.commands.insert(binding.id.clone(), binding) {
                return Err(EditorExtensionError::DuplicateId(previous.id).into());
            }
        }
        for field in inspector_fields {
            if field.owner != owner || !field.id.as_str().starts_with(&prefix) {
                return Err(ExtensionHostError::Namespace(field.id.as_str().into()));
            }
            if staged.commands.contains_key(&field.id) || staged.ids().any(|id| id == &field.id) {
                return Err(EditorExtensionError::DuplicateId(field.id).into());
            }
            if let Some(previous) = staged.inspector_fields.insert(field.id.clone(), field) {
                return Err(EditorExtensionError::DuplicateId(previous.id).into());
            }
        }
        staged.validate(&prefix)?;
        // Ownership is disjoint. Only publish after all fallible checks have passed.
        let instance = Arc::new(());
        self.catalog.replace_owner(&prefix, staged);
        self.owners.insert(owner.clone(), instance.clone());
        Ok(ExtensionInstallationLease { owner, instance })
    }

    fn live(&self, lease: &ExtensionInstallationLease) -> bool {
        self.owners
            .get(&lease.owner)
            .is_some_and(|current| Arc::ptr_eq(current, &lease.instance))
    }

    pub fn remove(
        &mut self,
        lease: &ExtensionInstallationLease,
    ) -> Result<bool, ExtensionHostError> {
        if !self.live(lease) {
            return Ok(false);
        }
        self.catalog.remove_owner(&format!("{}.", lease.owner));
        self.owners.remove(&lease.owner);
        Ok(true)
    }

    pub fn available(
        &self,
        id: &EditorExtensionId,
        session: &EditorSession,
        input: &ExtensionInput,
    ) -> bool {
        self.catalog.command(id).is_some_and(|command| {
            command
                .available
                .as_ref()
                .is_none_or(|predicate| predicate(session, input))
        })
    }

    pub fn plan(
        &self,
        id: &EditorExtensionId,
        session: &EditorSession,
        input: ExtensionInput,
    ) -> Result<ExtensionProposal, ExtensionHostError> {
        if !self.available(id, session, &input) {
            return Err(ExtensionHostError::Unavailable);
        }
        let binding = self
            .catalog
            .command(id)
            .ok_or(ExtensionHostError::Unavailable)?;
        let owner = self.owner(id).ok_or(ExtensionHostError::Unavailable)?;
        let commands = (binding.handler)(session, &input).map_err(ExtensionHostError::Handler)?;
        let mut targets = Vec::new();
        for command in &commands {
            check_grant(&binding.grant, command, session, &mut targets)?;
        }
        if !commands.is_empty() {
            let mut preview = session.snapshot_for_background()?;
            preview.apply(EditorCommand::Batch(commands.clone()))?;
            // Deleting a parent also targets every descendant removed by the batch.
            if binding.grant == ExtensionEditGrant::DocumentBatch {
                let remaining: std::collections::BTreeSet<_> = preview
                    .preview_scene()
                    .entities
                    .iter()
                    .map(|row| row.id)
                    .collect();
                for row in &session.preview_scene().entities {
                    if !remaining.contains(&row.id) {
                        if !session.selection().selectable(row.id) {
                            return Err(ExtensionHostError::Denied);
                        }
                        targets.push(row.id);
                    }
                }
            }
        }
        targets.sort_unstable();
        targets.dedup();
        Ok(ExtensionProposal {
            lease: ExtensionInstallationLease {
                owner: owner.into(),
                instance: self.owners[owner].clone(),
            },
            stamp: session.stamp(),
            selection: session.selection().entities().to_vec(),
            targets,
            commands,
            command_id: binding.id.clone(),
            input,
        })
    }

    pub fn commit<'a>(
        &self,
        workspace: impl Into<DocumentWorkspaceEdit<'a>>,
        active: DocumentId,
        proposal: ExtensionProposal,
    ) -> Result<bool, ExtensionHostError> {
        let mut workspace = workspace.into();
        let session = workspace.session(active)?;
        if !self.live(&proposal.lease)
            || proposal.stamp != session.stamp()
            || proposal.selection != session.selection().entities()
            || proposal
                .targets
                .iter()
                .any(|&id| !session.selection().selectable(id))
            || !self.available(&proposal.command_id, session, &proposal.input)
        {
            return Err(ExtensionHostError::Stale);
        }
        if proposal.commands.is_empty() {
            return Ok(false);
        }
        Ok(workspace.apply(active, EditorCommand::Batch(proposal.commands))?)
    }
}

fn check_grant(
    grant: &ExtensionEditGrant,
    command: &EditorCommand,
    session: &EditorSession,
    targets: &mut Vec<EntityUuid>,
) -> Result<(), ExtensionHostError> {
    use EditorCommand::*;
    let start = targets.len();
    match command {
        Batch(commands) => {
            for child in commands {
                check_grant(grant, child, session, targets)?;
            }
            return Ok(());
        }
        SetField {
            entities,
            component,
            path,
            ..
        }
        | PatchField {
            entities,
            component,
            path,
            ..
        } => {
            match grant {
                ExtensionEditGrant::DocumentBatch => {}
                ExtensionEditGrant::FieldWriteSelected {
                    component: allowed,
                    path: field,
                } if component == allowed
                    && path == field
                    && entities
                        .iter()
                        .all(|id| session.selection().entities().contains(id)) => {}
                _ => return Err(ExtensionHostError::Denied),
            }
            targets.extend(entities);
        }
        _ if *grant != ExtensionEditGrant::DocumentBatch => return Err(ExtensionHostError::Denied),
        DeclareAsset(_) => {}
        Create(row) => {
            targets.push(row.id);
            targets.extend(row.parent);
        }
        Rename { entity, .. } => targets.push(*entity),
        Reparent { entities, parent } => {
            targets.extend(entities);
            targets.extend(parent);
        }
        Delete(entities) | SetComponent { entities, .. } | RemoveComponent { entities, .. } => {
            targets.extend(entities)
        }
        RevertPrefabOverride(edit) | RevertPrefabOverrideToLayer { edit, .. } => {
            targets.push(edit.instance)
        }
    }
    if targets[start..]
        .iter()
        .any(|&id| !session.selection().selectable(id))
    {
        return Err(ExtensionHostError::Denied);
    }
    Ok(())
}
