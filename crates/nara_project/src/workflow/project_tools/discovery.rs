use super::{
    MAX_DESCRIPTOR_ITEMS, MAX_FRAME_BYTES, PROJECT_TOOLS_PROTOCOL_VERSION,
    ProjectToolsError as Error, Result,
};
use nara_core::{
    fs::{SafeDir, single_link},
    vfs::read_stream_bounded,
};
use nara_manifest::TargetCapabilityManifest;
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Write},
    path::Path,
};

const CACHE_FILE: &str = "tool_describe.json";
pub const TOOL_DESCRIPTOR_CACHE_PATH: &str = ".nara/tool_describe.json";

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
    fn validate(&self, identity: &str) -> Result<()> {
        if self.protocol_major != PROJECT_TOOLS_PROTOCOL_VERSION {
            return Err(Error::ProtocolMismatch(self.protocol_major));
        }
        if self.project_identity != identity || identity.trim().is_empty() {
            return Err(Error::IdentityMismatch);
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
            return Err(Error::Budget);
        }
        m.validate().map_err(|_| Error::InvalidDescriptor)
    }

    fn report(self, cached: bool) -> ToolDescribeReport {
        ToolDescribeReport {
            project_identity: self.project_identity,
            manifest: Some(self.manifest),
            from_cache: cached,
            trust_required: cached,
        }
    }

    pub fn read(project: &Path, identity: &str) -> Result<ToolDescribeReport> {
        let root = SafeDir::open_root(project)?;
        let file = match root
            .open_dir(".nara")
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
            return Err(Error::InvalidDescriptor);
        }
        let bytes = read_stream_bounded(file, MAX_FRAME_BYTES)?;
        let cached: Self = serde_json::from_slice(&bytes)?;
        cached.validate(identity)?;
        Ok(cached.report(true))
    }

    pub(super) fn publish(
        project: &Path,
        project_identity: String,
        manifest: TargetCapabilityManifest,
    ) -> Result<ToolDescribeReport> {
        let cache = Self {
            project_identity,
            manifest,
            protocol_major: PROJECT_TOOLS_PROTOCOL_VERSION,
        };
        cache.validate(&cache.project_identity)?;
        let bytes = serde_json::to_vec(&cache)?;
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(Error::Budget);
        }
        let root = SafeDir::open_root(project)?;
        let directory = root.ensure_dir(".nara")?;
        let mut staged = directory.stage_file(false)?;
        staged.file().write_all(&bytes)?;
        staged.file().sync_all()?;
        if !directory.is_same_directory(&root.open_dir(".nara")?)? {
            return Err(io::Error::other("tool cache directory changed").into());
        }
        staged.publish(CACHE_FILE, true)?;
        directory.sync_entries()?;
        root.sync_entries()?;
        Ok(cache.report(false))
    }
}
