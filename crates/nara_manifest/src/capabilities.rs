//! Delivery capabilities shared by project tools, Cook, and export targets.

use std::collections::{BTreeMap, BTreeSet};

use crate::{TargetProfileId, is_valid_plugin_id};
use serde::{Deserialize, Serialize};

/// A capability's consumer in the project lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TargetRole {
    Runtime,
    AuthoringTool,
    EditorUi,
    DevPlay,
}

/// One schema that a target can read or author.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentCapability {
    pub component_id: String,
    pub version: u32,
    pub layout_fingerprint: [u8; 32],
    pub supported_roles: BTreeSet<TargetRole>,
}

/// A custom product's writer and reader contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProductCapability {
    pub kind: String,
    pub writer_version: u32,
    pub reader_version: u32,
    pub supported_targets: Vec<TargetProfileId>,
}

/// Optional UI or authoring tool metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDescriptor {
    pub owner: String,
    pub tool_id: String,
    #[serde(default)]
    pub menu_label: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub window_geometry_hint: Option<String>,
    #[serde(default)]
    pub affects_cook_config: bool,
    pub cook_config_fingerprint: Option<[u8; 32]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchemaProvider {
    pub owner: String,
    pub components: Vec<ComponentCapability>,
}

/// A target identity and its delivery capabilities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetCapabilityManifest {
    pub target: TargetProfileId,
    pub host: String,
    pub source: String,
    pub purpose: TargetRole,
    pub schema_providers: Vec<SchemaProvider>,
    pub products: Vec<ProductCapability>,
    #[serde(default)]
    pub tools: Vec<ToolDescriptor>,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum CapabilityManifestError {
    #[error("invalid or incomplete capability descriptor")]
    InvalidDescriptor,
    #[error("duplicate {role:?} reader for {component_id}@{version}")]
    DuplicateComponent {
        role: TargetRole,
        component_id: String,
        version: u32,
    },
    #[error("duplicate reader for product '{kind}' on target '{target}'")]
    DuplicateProduct { target: String, kind: String },
}

impl TargetCapabilityManifest {
    /// Validate all advertised roles and targets before selecting a reader.
    pub fn validate(&self) -> Result<(), CapabilityManifestError> {
        use CapabilityManifestError::InvalidDescriptor;

        if self.source.trim().is_empty() || self.host.trim().is_empty() {
            return Err(InvalidDescriptor);
        }
        let mut providers = BTreeSet::new();
        let mut components = BTreeMap::new();
        for provider in &self.schema_providers {
            if !is_valid_plugin_id(&provider.owner) {
                return Err(InvalidDescriptor);
            }
            providers.insert(&provider.owner);
            for component in &provider.components {
                if !is_valid_plugin_id(&component.component_id)
                    || component.version == 0
                    || component.supported_roles.is_empty()
                {
                    return Err(InvalidDescriptor);
                }
                for &role in &component.supported_roles {
                    let key = (role, component.component_id.as_str(), component.version);
                    *components.entry(key).or_insert(0usize) += 1;
                }
            }
        }
        let mut products = BTreeMap::new();
        for product in &self.products {
            if !is_valid_plugin_id(&product.kind)
                || product.reader_version == 0
                || product.writer_version == 0
                || product.supported_targets.is_empty()
            {
                return Err(InvalidDescriptor);
            }
            for target in &product.supported_targets {
                let key = (target.as_str(), product.kind.as_str());
                *products.entry(key).or_insert(0usize) += 1;
            }
        }
        let mut tools = BTreeSet::new();
        for tool in &self.tools {
            if !is_valid_plugin_id(&tool.owner)
                || !is_valid_plugin_id(&tool.tool_id)
                || !tools.insert((&tool.owner, &tool.tool_id))
            {
                return Err(InvalidDescriptor);
            }
        }

        // Report the same conflicting key even if several providers are reordered.
        if let Some(((role, id, version), _)) = components.into_iter().find(|(_, n)| *n > 1) {
            return Err(CapabilityManifestError::DuplicateComponent {
                role,
                component_id: id.into(),
                version,
            });
        }
        if let Some(((target, kind), _)) = products.into_iter().find(|(_, n)| *n > 1) {
            return Err(CapabilityManifestError::DuplicateProduct {
                target: target.into(),
                kind: kind.into(),
            });
        }
        if providers.len() != self.schema_providers.len() {
            return Err(InvalidDescriptor);
        }
        Ok(())
    }

    pub fn runtime_components(&self) -> impl Iterator<Item = &ComponentCapability> {
        self.schema_providers
            .iter()
            .flat_map(|provider| &provider.components)
            .filter(|component| component.supported_roles.contains(&TargetRole::Runtime))
    }

    pub fn target_products(&self) -> impl Iterator<Item = &ProductCapability> {
        self.products
            .iter()
            .filter(|product| product.supported_targets.contains(&self.target))
    }

    /// BLAKE3 over the canonical target projection. Tags separate record types,
    /// lengths delimit strings, and all numbers use little-endian encoding.
    #[must_use]
    pub fn content_fingerprint(&self) -> [u8; 32] {
        let mut bytes = b"nara.target-capability.v1".to_vec();
        feed(&mut bytes, self.target.as_str());
        let components = self
            .runtime_components()
            .map(|c| (&c.component_id, c.version, c.layout_fingerprint))
            .collect::<BTreeSet<_>>();
        for (id, version, layout) in components {
            bytes.push(1);
            feed(&mut bytes, id);
            bytes.extend(version.to_le_bytes());
            bytes.extend(layout);
        }
        let products = self
            .target_products()
            .map(|p| (&p.kind, p.writer_version, p.reader_version))
            .collect::<BTreeSet<_>>();
        for (kind, writer, reader) in products {
            bytes.push(2);
            feed(&mut bytes, kind);
            bytes.extend(writer.to_le_bytes());
            bytes.extend(reader.to_le_bytes());
        }
        let tools = self
            .tools
            .iter()
            .filter(|tool| tool.affects_cook_config)
            .map(|tool| (&tool.owner, &tool.tool_id, tool.cook_config_fingerprint))
            .collect::<BTreeSet<_>>();
        for (owner, id, settings) in tools {
            bytes.push(3);
            feed(&mut bytes, owner);
            feed(&mut bytes, id);
            bytes.push(u8::from(settings.is_some()));
            if let Some(digest) = settings {
                bytes.extend(digest);
            }
        }
        nara_asset_core::source::content_digest(&bytes)
    }
}

fn feed(bytes: &mut Vec<u8>, text: &str) {
    bytes.extend((text.len() as u64).to_le_bytes());
    bytes.extend(text.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> TargetCapabilityManifest {
        TargetCapabilityManifest {
            target: TargetProfileId::new("web-wasm").unwrap(),
            host: "desktop".into(),
            source: "project-tool".into(),
            purpose: TargetRole::Runtime,
            schema_providers: vec![SchemaProvider {
                owner: "sample".into(),
                components: vec![ComponentCapability {
                    component_id: "sample.loot.Entry".into(),
                    version: 1,
                    layout_fingerprint: [7; 32],
                    supported_roles: [TargetRole::Runtime].into(),
                }],
            }],
            products: vec![ProductCapability {
                kind: "sample.loot.table".into(),
                writer_version: 2,
                reader_version: 1,
                supported_targets: vec![TargetProfileId::new("web-wasm").unwrap()],
            }],
            tools: vec![ToolDescriptor {
                owner: "sample".into(),
                tool_id: "loot.editor".into(),
                menu_label: Some("Loot".into()),
                description: Some("A description".into()),
                window_geometry_hint: Some("400x300".into()),
                affects_cook_config: false,
                cook_config_fingerprint: None,
            }],
        }
    }

    #[test]
    fn reader_keys_are_scoped_to_roles_and_targets() {
        let mut value = manifest();
        let mut editor = value.schema_providers[0].components[0].clone();
        editor.supported_roles = [TargetRole::EditorUi].into();
        editor.layout_fingerprint = [8; 32];
        value.schema_providers[0].components.push(editor);
        let mut desktop = value.products[0].clone();
        desktop.supported_targets = vec![TargetProfileId::new("desktop").unwrap()];
        desktop.reader_version += 1;
        value.products.push(desktop);
        value.validate().unwrap();

        value.schema_providers[0].components[1]
            .supported_roles
            .insert(TargetRole::Runtime);
        let bytes = serde_json::to_vec(&value).unwrap();
        let decoded: TargetCapabilityManifest = serde_json::from_slice(&bytes).unwrap();
        assert!(matches!(
            decoded.validate(),
            Err(CapabilityManifestError::DuplicateComponent {
                role: TargetRole::Runtime,
                version: 1,
                ..
            })
        ));
        value.schema_providers[0].components.pop();
        value.products[1]
            .supported_targets
            .push(value.target.clone());
        assert!(matches!(
            value.validate(),
            Err(CapabilityManifestError::DuplicateProduct { .. })
        ));
    }

    #[test]
    fn presentation_changes_do_not_change_fingerprint() {
        let mut changed = manifest();
        let original = manifest().content_fingerprint();
        changed.tools[0].menu_label = Some("Changed".into());
        changed.tools[0].description = Some("Changed description".into());
        changed.tools[0].window_geometry_hint = Some("1200x900".into());
        assert_eq!(original, changed.content_fingerprint());
    }

    #[test]
    fn only_selected_config_and_runtime_contracts_contribute() {
        let mut value = manifest();
        value.tools[0].affects_cook_config = true;
        let original = value.content_fingerprint();
        value.tools[0].description = None;
        value.host = "linux".into();
        let mut editor = value.schema_providers[0].components[0].clone();
        editor.supported_roles = [TargetRole::EditorUi].into();
        editor.version += 1;
        value.schema_providers[0].components.push(editor);
        assert_eq!(original, value.content_fingerprint());
        value.tools[0].cook_config_fingerprint = Some([3; 32]);
        assert_ne!(original, value.content_fingerprint());
    }

    #[test]
    fn delivery_changes_change_fingerprint() {
        let original = manifest().content_fingerprint();
        for change in 0..6 {
            let mut changed = manifest();
            match change {
                0 => changed.schema_providers[0].components[0].version += 1,
                1 => changed.schema_providers[0].components[0].layout_fingerprint[0] += 1,
                2 => changed.products[0].reader_version += 1,
                3 => changed.products[0].writer_version += 1,
                4 => changed.target = TargetProfileId::new("desktop").unwrap(),
                _ => changed.tools[0].affects_cook_config = true,
            }
            assert_ne!(original, changed.content_fingerprint());
        }
    }
}
