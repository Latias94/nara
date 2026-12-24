use nara_import_baozi::ModelImportWarning;

use super::{Diagnostic, DiagnosticSeverity};

impl From<&ModelImportWarning> for Diagnostic {
    fn from(warning: &ModelImportWarning) -> Self {
        use ModelImportWarning as Warning;

        let code = warning.code();
        let code = match code.strip_prefix("nara.model.") {
            _ if matches!(
                warning,
                Warning::RigIncompleteHumanoid { .. }
                    | Warning::DuplicateGeometry { .. }
                    | Warning::MissingBaseColorTexture { .. }
                    | Warning::DegenerateUvTriangles { .. }
                    | Warning::MissingTexcoordAttribute { .. }
            ) =>
            {
                code.to_owned()
            }
            Some(suffix) => format!("nara.import.{suffix}"),
            None => code.to_owned(),
        };
        let mut diagnostic = Self::new(code, DiagnosticSeverity::Warning, "import", "");
        diagnostic.message = match warning {
            Warning::UnusedMaterialOverride { slot } => {
                diagnostic.slot = Some(slot.clone());
                format!("material override {slot:?} has no matching primitive")
            }
            Warning::UnusedTextureOverride { slot } => {
                diagnostic.slot = Some(slot.clone());
                format!("texture override {slot:?} has no matching binding in a retained material")
            }
            Warning::DuplicateMaterialName {
                name,
                count,
                ordinal,
                product,
            } => {
                diagnostic.product_ref = *product;
                diagnostic.asset_id = product.map(|reference| reference.source_id());
                diagnostic.slot = Some(format!("material:gltf:{ordinal}"));
                format!(
                    "material {ordinal} uses an ordinal slot because {count} materials share the name {name:?}"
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
            Warning::RigIncompleteHumanoid { missing_bones } => {
                format!("Missing core humanoid bones: {}", missing_bones.join(", "))
            }
            Warning::MissingBaseColorTexture {
                material_ordinal,
                material_name,
            } => {
                diagnostic.slot = Some(format!("material:gltf:{material_ordinal}"));
                format!(
                    "material {material_ordinal} ({material_name:?}) has UVs but no base-color texture"
                )
            }
            Warning::DegenerateUvTriangles {
                mesh_ordinal,
                primitive,
                degenerate_count,
                total_triangles,
            } => {
                format!(
                    "mesh {mesh_ordinal}, primitive {primitive}: {degenerate_count} of {total_triangles} triangles have degenerate UVs"
                )
            }
            Warning::MissingTexcoordAttribute {
                mesh_ordinal,
                primitive,
                expected_set,
            } => {
                format!(
                    "mesh {mesh_ordinal}, primitive {primitive} is missing TEXCOORD_{expected_set}"
                )
            }
            Warning::DuplicateGeometry {
                primary_mesh_ordinal,
                primary_primitive,
                duplicate_mesh_ordinal,
                duplicate_primitive,
                geometry_hash,
            } => {
                format!(
                    "mesh {duplicate_mesh_ordinal}, primitive {duplicate_primitive} duplicates mesh {primary_mesh_ordinal}, primitive {primary_primitive} ({geometry_hash})"
                )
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
