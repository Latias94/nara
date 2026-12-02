use nara_import_baozi::ModelImportWarning;

use super::{Diagnostic, DiagnosticSeverity};

impl From<&ModelImportWarning> for Diagnostic {
    fn from(warning: &ModelImportWarning) -> Self {
        use ModelImportWarning as Warning;

        let code = warning.code();
        let code = match code.strip_prefix("nara.model.") {
            Some(suffix) => format!("nara.import.{suffix}"),
            None => code.to_owned(),
        };
        let mut diagnostic = Self::new(code, DiagnosticSeverity::Warning, "import", "");
        diagnostic.message = match warning {
            Warning::DuplicateMaterialName {
                name,
                count,
                ordinal,
                product,
            } => {
                diagnostic.product_ref = Some(*product);
                diagnostic.asset_id = Some(product.source_id());
                format!(
                    "material {ordinal} uses an ordinal product ID because {count} materials share the name {name:?}"
                )
            }
            Warning::DuplicateNodeName {
                name,
                count,
                ordinal,
                node,
            } => {
                diagnostic.entity_id = Some(*node);
                format!(
                    "node {ordinal} uses an ordinal ID because {count} siblings share the name {name:?}"
                )
            }
            Warning::NodePathFallback {
                name,
                ordinal,
                node,
                ancestor,
            } => {
                diagnostic.entity_id = Some(*node);
                format!(
                    "node {ordinal} ({name:?}) uses an ordinal ID because ancestor {ancestor} has no stable name path"
                )
            }
            Warning::GeometryRepair {
                mesh_ordinal,
                primitive,
                kind,
            } => {
                format!("mesh {mesh_ordinal}, primitive {primitive}: {kind:?}")
            }
            Warning::Baozi(original) => {
                if let Some(location) = &original.location {
                    diagnostic.path = location.path.as_ref().map(ToString::to_string);
                    diagnostic.line = location.line;
                    diagnostic.column = location.column;
                }
                original.message.clone()
            }
            _ => warning.code().to_owned(),
        };
        diagnostic
    }
}
