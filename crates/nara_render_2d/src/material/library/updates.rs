//! Code-first material library publication and source observations.

use std::{collections::BTreeMap, sync::Arc};

use nara_asset::AssetPath;
use nara_ecs::Resource;
use nara_render_core::shader::MAX_SHADER_SOURCE_BYTES;

use super::{Generation, Material2dGeneration, MaterialShaderInput};
use crate::material::{Material2dDeclaration, MaterialShaderArtifact, ShaderCompileError};

const MAX_DECLARATIONS: usize = 64;
const MAX_INPUTS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterialShaderInputObservation {
    path: AssetPath,
    digest: Option<[u8; 32]>,
}

impl MaterialShaderInputObservation {
    #[must_use]
    pub fn path(&self) -> &AssetPath {
        &self.path
    }

    #[must_use]
    pub fn digest(&self) -> Option<[u8; 32]> {
        self.digest
    }
}

#[derive(Debug)]
struct Entry {
    declaration: Arc<Material2dDeclaration>,
    current: Option<Material2dGeneration>,
    next_sequence: u64,
    attempted_paths: Vec<AssetPath>,
    observations: Vec<MaterialShaderInputObservation>,
    failure: Option<MaterialUpdateError>,
}

/// A finite material-local publication owner, independent from native pipeline caches.
///
/// Source readers remain caller-owned and capability scoped. Ordered WGSL fragments are an
/// explicit source manifest, not a parsed import language. Failed/missing reads participate in
/// dependency observation; a failed edit never removes a current compatible generation.
#[derive(Debug, Resource)]
pub struct Material2dLibrary {
    identity: Arc<()>,
    entries: BTreeMap<String, Entry>,
}

impl Default for Material2dLibrary {
    fn default() -> Self {
        Self {
            identity: Arc::new(()),
            entries: BTreeMap::new(),
        }
    }
}

/// An effect-free compiled edit retaining its exact expected current generation and library.
#[derive(Debug, Clone)]
pub struct PreparedMaterial2dUpdate {
    owner: Arc<()>,
    previous: Option<Material2dGeneration>,
    candidate: Material2dGeneration,
}

impl PreparedMaterial2dUpdate {
    #[must_use]
    pub fn candidate(&self) -> &Material2dGeneration {
        &self.candidate
    }
}

impl Material2dLibrary {
    pub fn declare(
        &mut self,
        declaration: Material2dDeclaration,
    ) -> Result<(), MaterialUpdateError> {
        if self.entries.contains_key(declaration.id()) {
            return Err(MaterialUpdateError::DuplicateDeclaration(
                declaration.id().to_owned(),
            ));
        }
        if self.entries.len() == MAX_DECLARATIONS {
            return Err(MaterialUpdateError::DeclarationLimit);
        }
        self.entries.insert(
            declaration.id().to_owned(),
            Entry {
                declaration: Arc::new(declaration),
                current: None,
                next_sequence: 1,
                attempted_paths: Vec::new(),
                observations: Vec::new(),
                failure: None,
            },
        );
        Ok(())
    }

    #[must_use]
    pub fn current(&self, id: &str) -> Option<&Material2dGeneration> {
        self.entries.get(id)?.current.as_ref()
    }

    #[must_use]
    pub fn last_failure(&self, id: &str) -> Option<&MaterialUpdateError> {
        self.entries.get(id)?.failure.as_ref()
    }

    #[must_use]
    pub fn observations(&self, id: &str) -> Option<&[MaterialShaderInputObservation]> {
        Some(&self.entries.get(id)?.observations)
    }

    /// Selects dependencies in the current or latest attempted source cut.
    #[must_use]
    pub fn affected_by(&self, path: &AssetPath) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|(_, entry)| {
                entry.attempted_paths.contains(path)
                    || entry.current.as_ref().is_some_and(|generation| {
                        generation.inputs().iter().any(|input| input.path() == path)
                    })
            })
            .map(|(id, _)| id.as_str())
            .collect()
    }

    /// Compiles an explicitly ordered WGSL source closure without changing current publication.
    ///
    /// The reader returns actual immutable source bytes and owns path authorization and physical
    /// I/O. No ambient filesystem or hidden include parser is used here.
    pub fn prepare_update(
        &mut self,
        id: &str,
        paths: &[AssetPath],
        mut read: impl FnMut(&AssetPath) -> Result<Arc<str>, String>,
    ) -> Result<PreparedMaterial2dUpdate, MaterialUpdateError> {
        validate_paths(paths)?;
        let entry = self
            .entries
            .get_mut(id)
            .ok_or_else(|| MaterialUpdateError::UnknownDeclaration(id.to_owned()))?;
        entry.attempted_paths = paths.to_vec();
        entry.observations.clear();
        match prepare(entry, paths, &mut read) {
            Ok(candidate) => Ok(PreparedMaterial2dUpdate {
                owner: Arc::clone(&self.identity),
                previous: entry.current.clone(),
                candidate,
            }),
            Err(error) => {
                entry.failure = Some(error.clone());
                Err(error)
            }
        }
    }

    /// Publishes into the original baseline after re-reading the captured source cut.
    ///
    /// A stale/foreign candidate performs no reads or current publication. Source drift or read
    /// failure preserves the candidate and compatible last-good for explicit retry.
    pub fn publish(
        &mut self,
        prepared: &PreparedMaterial2dUpdate,
        mut read: impl FnMut(&AssetPath) -> Result<Arc<str>, String>,
    ) -> Result<Material2dGeneration, MaterialUpdateError> {
        if !Arc::ptr_eq(&self.identity, &prepared.owner) {
            return Err(MaterialUpdateError::ForeignUpdate);
        }
        let id = prepared.candidate.declaration().id();
        let entry = self
            .entries
            .get_mut(id)
            .ok_or_else(|| MaterialUpdateError::UnknownDeclaration(id.to_owned()))?;
        if entry.current != prepared.previous {
            return Err(MaterialUpdateError::StaleUpdate);
        }
        let mut bytes = 0_usize;
        for input in prepared.candidate.inputs() {
            let source =
                read(input.path()).map_err(|message| MaterialUpdateError::SourceUnavailable {
                    path: input.path.clone(),
                    message,
                })?;
            bytes = bytes
                .checked_add(source.len())
                .ok_or(MaterialUpdateError::SourceLimit)?;
            if bytes > MAX_SHADER_SOURCE_BYTES {
                return Err(MaterialUpdateError::SourceLimit);
            }
            if *blake3::hash(source.as_bytes()).as_bytes() != input.digest {
                return Err(MaterialUpdateError::SourceChanged(input.path.clone()));
            }
        }
        entry.current = Some(prepared.candidate.clone());
        entry.attempted_paths.clear();
        entry.observations = prepared
            .candidate
            .inputs()
            .iter()
            .map(|input| MaterialShaderInputObservation {
                path: input.path.clone(),
                digest: Some(input.digest),
            })
            .collect();
        entry.failure = None;
        Ok(prepared.candidate.clone())
    }
}

fn validate_paths(paths: &[AssetPath]) -> Result<(), MaterialUpdateError> {
    if paths.is_empty() || paths.len() > MAX_INPUTS {
        return Err(MaterialUpdateError::SourceLimit);
    }
    for (index, path) in paths.iter().enumerate() {
        if paths[..index].contains(path) {
            return Err(MaterialUpdateError::DuplicateSource(path.clone()));
        }
    }
    Ok(())
}

fn prepare(
    entry: &mut Entry,
    paths: &[AssetPath],
    read: &mut impl FnMut(&AssetPath) -> Result<Arc<str>, String>,
) -> Result<Material2dGeneration, MaterialUpdateError> {
    let sequence = entry.next_sequence;
    let next_sequence = sequence
        .checked_add(1)
        .ok_or(MaterialUpdateError::GenerationExhausted)?;
    let mut inputs = Vec::with_capacity(paths.len());
    let mut bytes = 0_usize;
    for path in paths {
        let source = read(path).map_err(|message| {
            entry.observations.push(MaterialShaderInputObservation {
                path: path.clone(),
                digest: None,
            });
            MaterialUpdateError::SourceUnavailable {
                path: path.clone(),
                message,
            }
        })?;
        bytes = bytes
            .checked_add(source.len())
            .ok_or(MaterialUpdateError::SourceLimit)?;
        if bytes > MAX_SHADER_SOURCE_BYTES {
            return Err(MaterialUpdateError::SourceLimit);
        }
        let input = MaterialShaderInput::new(path.clone(), source);
        entry.observations.push(MaterialShaderInputObservation {
            path: path.clone(),
            digest: Some(input.digest),
        });
        inputs.push(input);
    }
    let generation = compile_inputs(
        sequence,
        Arc::clone(&entry.declaration),
        inputs.into_boxed_slice(),
    )?;
    entry.next_sequence = next_sequence;
    Ok(generation)
}

fn compile_inputs(
    sequence: u64,
    declaration: Arc<Material2dDeclaration>,
    inputs: Box<[MaterialShaderInput]>,
) -> Result<Material2dGeneration, MaterialUpdateError> {
    let bytes = inputs
        .iter()
        .try_fold(inputs.len(), |bytes, input| {
            bytes
                .checked_add(input.source().len())
                .filter(|bytes| *bytes <= MAX_SHADER_SOURCE_BYTES)
        })
        .ok_or(MaterialUpdateError::SourceLimit)?;
    let mut assembled = String::with_capacity(bytes);
    for input in inputs.iter() {
        assembled.push_str(input.source());
        assembled.push('\n');
    }
    let shader = MaterialShaderArtifact::compile(&declaration, &assembled)?;
    Ok(Material2dGeneration {
        inner: Arc::new(Generation {
            sequence,
            declaration,
            shader,
            inputs,
        }),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MaterialUpdateError {
    #[error(transparent)]
    Shader(#[from] ShaderCompileError),
    #[error("material declaration {0} already exists")]
    DuplicateDeclaration(String),
    #[error("material declaration {0} is unknown")]
    UnknownDeclaration(String),
    #[error("material declarations exceed the finite library limit")]
    DeclarationLimit,
    #[error("material Shader source closure exceeds its finite input/byte limit")]
    SourceLimit,
    #[error("material Shader input {0:?} appears more than once")]
    DuplicateSource(AssetPath),
    #[error("material Shader input {path:?} is unavailable: {message}")]
    SourceUnavailable { path: AssetPath, message: String },
    #[error("material Shader input {0:?} changed after preparation")]
    SourceChanged(AssetPath),
    #[error("material generation sequence is exhausted")]
    GenerationExhausted,
    #[error("material update belongs to another library")]
    ForeignUpdate,
    #[error("material update no longer matches its original publication baseline")]
    StaleUpdate,
}
