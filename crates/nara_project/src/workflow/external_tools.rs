//! Inspect project-owned external importer declarations without executing project code.
//! A project can describe tools but cannot grant itself trust.
use crate::ProjectManifest;
use nara_dev_protocol::external_tool::ExternalToolSpec;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExternalImporters {
    tools: Vec<ExternalToolSpec>,
}

/// Parses `[plugins.external_importers]` without consuming or rewriting other plugin data.
/// Registration takes place in `AuthoringSession::open_with_trust` during delivery.
pub fn external_importers(
    manifest: &ProjectManifest,
) -> Result<Vec<ExternalToolSpec>, Box<super::diagnostics::Diagnostic>> {
    let Some(config) = manifest.plugins.get("external_importers") else {
        return Ok(Vec::new());
    };
    let invalid = |message: String| {
        Box::new(
            super::diagnostics::Diagnostic::error(
                "nara.manifest.external_importers",
                "manifest",
                message,
            )
            .at_path("nara.toml"),
        )
    };
    let config: ExternalImporters = config
        .clone()
        .try_into()
        .map_err(|e: toml::de::Error| invalid(e.to_string()))?;
    if config.tools.len() > 64 {
        return Err(invalid("too many external importers".into()));
    }
    let mut seen_ids = std::collections::BTreeSet::new();
    for spec in &config.tools {
        spec.validate()
            .map_err(|e| invalid(format!("{}: {e}", spec.tool_id)))?;
        if !seen_ids.insert(spec.tool_id.as_str()) {
            return Err(invalid(format!(
                "duplicate external importer tool_id '{}'",
                spec.tool_id
            )));
        }
    }
    Ok(config.tools)
}
