use nara_asset::ImportError;

use super::{Diagnostic, DiagnosticSeverity, path_text};
use crate::workflow::delivery::DeliveryError;

impl From<&DeliveryError> for Diagnostic {
    fn from(error: &DeliveryError) -> Self {
        use DeliveryError as Delivery;

        let (code, stage) = match error {
            Delivery::Project(error) => return Self::from(error),
            Delivery::Build(error) => return Self::from(error),
            Delivery::SchemaCache(error) => return Self::from(error),
            Delivery::AssetScan(error) => return Self::from(error),
            Delivery::Prefab(error) => return Self::from(error.as_ref()),
            Delivery::Import(error) => return Self::from(error),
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
            Delivery::MissingProduct { .. } => ("missing_product", "cook"),
            Delivery::AssetImporter { .. } => ("asset_importer", "assets"),
            Delivery::WrongProductKind { .. } => ("wrong_product_kind", "cook"),
            Delivery::Asset { .. } => ("cook_asset", "cook"),
            Delivery::Archive(_) => ("archive", "cook"),
            Delivery::RecookRequired(_) => ("recook_required", "cook"),
            Delivery::AssetBuildManifest(_) => ("asset_build_manifest", "cook"),
            Delivery::PsoManifest(_) => ("pso_manifest", "cook"),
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
            Delivery::AssetImporter { id, path, .. } | Delivery::Asset { id, path, .. } => {
                diagnostic.path = Some(path.clone());
                diagnostic.asset_id = Some(*id);
            }
            Delivery::MissingAsset(id) => diagnostic.asset_id = Some(*id),
            Delivery::MissingDeliveryProfile
            | Delivery::BitmaskLabels(_)
            | Delivery::WebBootRequiresStaticDir
            | Delivery::MissingWebBootModule(_) => diagnostic.path = Some("nara.toml".into()),
            Delivery::DestinationExists(path)
            | Delivery::InvalidWasmArtifact(path)
            | Delivery::IncompleteWebBundle(path)
            | Delivery::ExtraFile { path, .. }
            | Delivery::WebStatic { path, .. } => diagnostic.path = Some(path_text(path)),
            _ => {}
        }
        diagnostic
    }
}

impl From<&ImportError> for Diagnostic {
    fn from(error: &ImportError) -> Self {
        let code = match error {
            ImportError::UnknownImporter(_) => "unknown_importer",
            ImportError::SourceTooLarge { .. } => "source_too_large",
            ImportError::ResolveDependency { .. } if super::import_tool_error(error) => {
                "dependency_io"
            }
            ImportError::ResolveDependency { .. } => "resolve_dependency",
            ImportError::ReadDependency { .. } => "read_dependency",
            ImportError::NoProjectSource | ImportError::NoDependencySource(_) => {
                "dependency_unavailable"
            }
            ImportError::Adapter(_) if super::import_tool_error(error) => "dependency_io",
            _ => "failed",
        };
        let mut diagnostic = Self::new(
            format!("nara.import.{code}"),
            DiagnosticSeverity::Error,
            "import",
            error.to_string(),
        );
        match error {
            ImportError::ResolveDependency { path, .. } => diagnostic.path = Some(path.clone()),
            ImportError::ReadDependency { id, .. } => diagnostic.asset_id = Some(*id),
            _ => {}
        }
        diagnostic
    }
}
