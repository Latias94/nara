use nara_core::{
    ProjectWorkspaceLayout,
    fs::{SafeDir, single_link},
    vfs::read_stream_bounded,
};
use nara_manifest::TargetCapabilityManifest;
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Write},
    path::Path,
};

pub const PROJECT_TOOLS_PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 256 * 1024;
pub const MAX_DESCRIPTOR_ITEMS: usize = 1024;
const CACHE_FILE: &str = ProjectWorkspaceLayout::TOOL_DESCRIBE_FILE;
pub const TOOL_DESCRIPTOR_CACHE_PATH: &str = ProjectWorkspaceLayout::TOOL_DESCRIBE_REL;

#[derive(Debug, thiserror::Error)]
pub enum ToolCacheError {
    #[error("unsupported project tools protocol major {0}")]
    ProtocolMismatch(u32),
    #[error("tool project identity mismatch")]
    IdentityMismatch,
    #[error("invalid or incomplete tool descriptor")]
    InvalidDescriptor,
    #[error("project tool budget exceeded")]
    Budget,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolDescribeReport {
    pub project_identity: String,
    pub manifest: Option<TargetCapabilityManifest>,
    pub from_cache: bool,
    pub trust_required: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDescriptorCache {
    protocol_major: u32,
    project_identity: String,
    manifest: TargetCapabilityManifest,
}

impl ToolDescriptorCache {
    fn validate(&self, identity: &str) -> Result<(), ToolCacheError> {
        if self.protocol_major != PROJECT_TOOLS_PROTOCOL_VERSION {
            return Err(ToolCacheError::ProtocolMismatch(self.protocol_major));
        }
        if self.project_identity != identity || identity.trim().is_empty() {
            return Err(ToolCacheError::IdentityMismatch);
        }
        let m = &self.manifest;
        let mut items = m.schema_providers.len() + m.tools.len() + m.products.len();
        for provider in &m.schema_providers {
            for component in &provider.components {
                items += 1 + component.supported_roles.len();
            }
        }
        for product in &m.products {
            items += product.supported_targets.len();
        }
        if items > MAX_DESCRIPTOR_ITEMS {
            return Err(ToolCacheError::Budget);
        }
        m.validate().map_err(|_| ToolCacheError::InvalidDescriptor)
    }

    fn report(self, cached: bool) -> ToolDescribeReport {
        ToolDescribeReport {
            project_identity: self.project_identity,
            manifest: Some(self.manifest),
            from_cache: cached,
            trust_required: cached,
        }
    }

    pub fn read(project: &Path, identity: &str) -> Result<ToolDescribeReport, ToolCacheError> {
        let root = SafeDir::open_root(project)?;
        let file = match root
            .open_nested_dir(ProjectWorkspaceLayout::TOOLS_COMPONENTS)
            .and_then(|dir| dir.open_file(CACHE_FILE))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ToolDescribeReport {
                    project_identity: identity.into(),
                    manifest: None,
                    from_cache: false,
                    trust_required: true,
                });
            }
            Err(error) => return Err(error.into()),
        };
        if !single_link(&file)? {
            return Err(ToolCacheError::InvalidDescriptor);
        }
        let bytes = read_stream_bounded(file, MAX_FRAME_BYTES)?;
        let cached: Self = serde_json::from_slice(&bytes)?;
        cached.validate(identity)?;
        Ok(cached.report(true))
    }

    pub fn publish(
        project: &Path,
        project_identity: String,
        manifest: TargetCapabilityManifest,
    ) -> Result<ToolDescribeReport, ToolCacheError> {
        let cache = Self {
            project_identity,
            manifest,
            protocol_major: PROJECT_TOOLS_PROTOCOL_VERSION,
        };
        cache.validate(&cache.project_identity)?;
        let bytes = serde_json::to_vec(&cache)?;
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(ToolCacheError::Budget);
        }
        let root = SafeDir::open_root(project)?;
        let directory = root.ensure_nested_dir(ProjectWorkspaceLayout::TOOLS_COMPONENTS)?;
        let mut staged = directory.stage_file(false)?;
        staged.file().write_all(&bytes)?;
        staged.file().sync_all()?;
        if !directory
            .is_same_directory(&root.open_nested_dir(ProjectWorkspaceLayout::TOOLS_COMPONENTS)?)?
        {
            return Err(io::Error::other("tool cache directory changed").into());
        }
        staged.publish(CACHE_FILE, true)?;
        directory.sync_entries()?;
        root.sync_entries()?;
        Ok(cache.report(false))
    }
}
