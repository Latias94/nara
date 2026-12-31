use std::io::ErrorKind;

use nara_asset::cooked::NpakError;

use super::{Diagnostic, DiagnosticSeverity, extract_import_diagnostics, path_text};
use crate::delivery::DeliveryError;

/// Expands a [`DeliveryError`] into one or more structured diagnostics, preserving
/// multi-error compiler batches (such as single-pass Fret diagnostics).
pub fn extract_delivery_diagnostics(error: &DeliveryError) -> Vec<Diagnostic> {
    match error {
        DeliveryError::Dependency { chain, source } => extract_delivery_diagnostics(source)
            .into_iter()
            .map(|diagnostic| diagnostic.with_dependency_chain(chain))
            .collect(),
        DeliveryError::Import(source) => extract_import_diagnostics(source),
        DeliveryError::AssetImport { id, path, source } => {
            let expanded = extract_import_diagnostics(source);
            expanded
                .into_iter()
                .map(|mut diagnostic| {
                    let keep_child_path = (diagnostic.code.starts_with("nara.ui.fret.")
                        || diagnostic.code.starts_with("nara.graph."))
                        && diagnostic.path.is_some();
                    if !keep_child_path {
                        diagnostic = diagnostic.at_path(path);
                    }
                    diagnostic.asset_id = Some(*id);
                    diagnostic
                })
                .collect()
        }
        _ => vec![Diagnostic::from(error)],
    }
}

impl From<&DeliveryError> for Diagnostic {
    fn from(error: &DeliveryError) -> Self {
        use DeliveryError as Delivery;

        let (code, stage) = match error {
            #[cfg(feature = "web-export")]
            Delivery::WebIntegrity(_) => ("web_integrity", "export"),
            Delivery::FontDelivery(_) => ("font_delivery", "cook"),
            Delivery::Project(error) => return Self::from(error),
            Delivery::Build(error) => return Self::from(error),
            Delivery::SchemaCache(error) => return Self::from(error),
            Delivery::AssetScan(error) => return Self::from(error),
            Delivery::Prefab(error) => return Self::from(error.as_ref()),
            Delivery::Import(error) => return Self::from(error),
            Delivery::Dependency { chain, source } => {
                return Self::from(source.as_ref()).with_dependency_chain(chain);
            }
            Delivery::ExportProfile(_) | Delivery::ImportTargetLimit => {
                ("export_profile", "manifest")
            }
            Delivery::MissingDeliveryProfile => ("missing_profile", "manifest"),
            Delivery::UntrustedProject => ("untrusted_project", "export"),
            Delivery::Interrupted => ("interrupted", "cook"),
            Delivery::ExportInterrupted => ("interrupted", "export"),
            Delivery::DestinationExists(_) => ("destination_exists", "export"),
            Delivery::InvalidExecutableName => ("invalid_executable_name", "export"),
            Delivery::MissingWebTarget => ("missing_web_target", "export"),
            Delivery::WasmBindgenDependency { .. } => ("wasm_bindgen_dependency", "export"),
            Delivery::MissingWasmBindgen { .. } => ("missing_wasm_bindgen", "export"),
            Delivery::WasmBindgenVersion { .. } => ("wasm_bindgen_version", "export"),
            Delivery::WebToolIo { .. } => ("web_tool_io", "export"),
            Delivery::WebToolFailed { .. } => ("web_tool_failed", "export"),
            Delivery::InvalidWasmArtifact(_) => ("invalid_wasm_artifact", "export"),
            Delivery::IncompleteWebBundle(_) => ("incomplete_web_bundle", "export"),
            Delivery::MissingWebEntryPoint { .. } => ("missing_web_entry_point", "export"),
            Delivery::InvalidWebBundle { .. } => ("invalid_web_bundle", "export"),
            Delivery::MissingLockfile(_) => ("missing_lockfile", "export"),
            Delivery::LockfileChanged(_) => ("lockfile_changed", "export"),
            Delivery::WebStatic { source, .. } | Delivery::ExtraFile { source, .. }
                if source.kind() != ErrorKind::InvalidInput =>
            {
                ("io", "export")
            }
            Delivery::WebStatic { .. } => ("web_static", "export"),
            Delivery::ExtraFile { .. } => ("extra_file", "export"),
            Delivery::WebBootRequiresStaticDir => ("web_boot_requires_static_dir", "export"),
            Delivery::WebBootBudget { .. } => ("web_boot_budget", "export"),
            Delivery::MissingWebBootModule(_) => ("missing_web_boot_module", "export"),
            Delivery::Schema(_) => ("schema", "schema"),
            Delivery::Catalog(_) => ("catalog", "schema"),
            Delivery::BitmaskLabels(_) => ("bitmask_labels", "manifest"),
            Delivery::MissingComponentSchema { .. } | Delivery::MissingPrefabSchema { .. } => {
                ("missing_component_schema", "schema")
            }
            Delivery::MissingAsset(_) => ("missing_asset", "assets"),
            Delivery::StaleBakedScene { .. } => ("stale_baked_scene", "scene"),
            Delivery::RequiresRgba8 { .. } => ("requires_rgba8", "cook"),
            Delivery::MissingProduct { .. } => ("missing_product", "cook"),
            Delivery::AssetImporter { .. } => ("asset_importer", "assets"),
            Delivery::WrongProductKind { .. } => ("wrong_product_kind", "cook"),
            Delivery::Asset { .. } => ("cook_asset", "cook"),
            Delivery::AssetImport { id, path, source } => {
                let mut diagnostic = Self::from(source.as_ref());
                if !diagnostic.code.starts_with("nara.graph.") || diagnostic.path.is_none() {
                    diagnostic = diagnostic.at_path(path);
                }
                diagnostic.asset_id = Some(*id);
                return diagnostic;
            }
            Delivery::AssetIo { .. } | Delivery::Archive(NpakError::Io(_)) => ("io", "cook"),
            Delivery::Archive(_) => ("archive", "cook"),
            Delivery::RecookRequired(_) => ("recook_required", "cook"),
            Delivery::AssetBuildManifest(_) => ("asset_build_manifest", "cook"),
            #[cfg(feature = "3d")]
            Delivery::PsoManifest(_) => ("pso_manifest", "cook"),
            Delivery::InsufficientSpace { .. } => ("insufficient-space", "cook"),
            Delivery::Io(_) => ("io", "cook"),
        };
        let mut diagnostic = Self::new(
            format!("nara.delivery.{code}"),
            DiagnosticSeverity::Error,
            stage,
            error.to_string(),
        );
        match error {
            Delivery::MissingProduct {
                reference,
                source_path,
                owner,
                owner_path,
            } => {
                diagnostic.asset_id = Some(reference.source_id());
                diagnostic.path = source_path.clone();
                diagnostic.product_ref = Some(*reference);
                diagnostic.owner_ref = *owner;
                diagnostic.owner_path = owner_path.clone();
            }
            Delivery::WrongProductKind {
                owner, reference, ..
            } => {
                diagnostic.asset_id = Some(reference.source_id());
                diagnostic.product_ref = Some(*reference);
                diagnostic.owner_ref = Some(*owner);
            }
            Delivery::MissingComponentSchema {
                id,
                path,
                component,
                ..
            }
            | Delivery::MissingPrefabSchema {
                id,
                path,
                component,
                ..
            } => {
                diagnostic.path = Some(path.clone());
                diagnostic.asset_id = Some(*id);
                diagnostic.component_id =
                    nara_reflect::ComponentTypeId::try_new(component.as_str()).ok();
            }
            Delivery::AssetImporter { id, path, .. }
            | Delivery::Asset { id, path, .. }
            | Delivery::AssetIo { id, path, .. } => {
                diagnostic.path = Some(path.clone());
                diagnostic.asset_id = Some(*id);
            }
            Delivery::RequiresRgba8 { reference, .. } => {
                diagnostic.asset_id = Some(reference.source_id());
                diagnostic.product_ref = Some(*reference);
            }
            Delivery::MissingAsset(id) => diagnostic.asset_id = Some(*id),
            Delivery::StaleBakedScene {
                id,
                authored_scene_path,
                first_changed_dependency,
                delivery_scenes,
                ..
            } => {
                diagnostic.asset_id = Some(*id);
                diagnostic.path = Some(first_changed_dependency.clone());
                diagnostic.owner_path = Some(authored_scene_path.clone());
                if let Some(scene) = delivery_scenes.iter().find(|scene| scene.entry_uuid == *id) {
                    diagnostic = diagnostic.with_dependency_chain(&scene.dependency_chain);
                }
            }
            Delivery::MissingDeliveryProfile
            | Delivery::BitmaskLabels(_)
            | Delivery::WebBootRequiresStaticDir
            | Delivery::MissingWebBootModule(_) => diagnostic.path = Some("nara.toml".into()),
            Delivery::DestinationExists(path)
            | Delivery::InvalidWasmArtifact(path)
            | Delivery::IncompleteWebBundle(path)
            | Delivery::MissingWebEntryPoint { path, .. }
            | Delivery::InvalidWebBundle { path, .. }
            | Delivery::MissingLockfile(path)
            | Delivery::LockfileChanged(path)
            | Delivery::ExtraFile { path, .. }
            | Delivery::WebStatic { path, .. } => diagnostic.path = Some(path_text(path)),
            _ => {}
        }
        if diagnostic.dependency_chain.is_empty()
            && let (Some(owner), Some(reference)) = (diagnostic.owner_ref, diagnostic.product_ref)
            && owner != reference
        {
            diagnostic.dependency_chain = vec![owner, reference];
        }
        diagnostic
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::FailureKind;
    use std::{io, path::PathBuf};

    #[test]
    fn delivery_preserves_tool_exit_codes_for_wrapped_io_errors() {
        let denied = || io::Error::from(ErrorKind::PermissionDenied);
        for error in [
            DeliveryError::Io(denied()),
            DeliveryError::Archive(NpakError::Io(denied())),
            DeliveryError::AssetIo {
                id: "0193f300-657f-7000-8000-000000000101".parse().unwrap(),
                path: "assets/fixture.bin".into(),
                source: denied(),
            },
            DeliveryError::AssetImport {
                id: "0193f300-657f-7000-8000-000000000101".parse().unwrap(),
                path: "assets/fixture.bin".into(),
                source: Box::new(nara_asset::ImportError::adapter(denied())),
            },
            DeliveryError::WebStatic {
                path: PathBuf::from("site"),
                source: denied(),
            },
            DeliveryError::ExtraFile {
                path: PathBuf::from("runtime"),
                source: denied(),
            },
        ] {
            let diagnostic = Diagnostic::from(&error);
            assert_eq!(
                FailureKind::from_diagnostics(&[diagnostic]),
                Some(FailureKind::Tool)
            );
        }
    }
}
