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
                    | Warning::VrmLenientFallback { .. }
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
                slot,
                material_ordinal,
                material_name,
            } => {
                diagnostic.slot = Some(slot.clone());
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
            Warning::VrmLenientFallback { strict_error } => {
                format!("VRM strict import failed ({strict_error}); retried in lenient mode")
            }
            Warning::PostProcess { pass, message, .. } => {
                format!("baozi postprocess [{pass}]: {message}")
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

#[test]
fn missing_texture_diagnostics_use_resolved_material_slots() {
    use nara_asset::{AssetMeta, AssetSourcePath, ImportContext};
    let path = AssetSourcePath::new("assets/materials.gltf").unwrap();
    let meta = AssetMeta::from_ron(
        r#"(id: "036d94a6-5967-11ed-aebe-0242ac120002", importer: "nara.baozi", settings: ())"#,
    )
    .unwrap();
    let model = br#"{
        "asset":{"version":"2.0"}, "scene":0, "scenes":[{"nodes":[0]}], "nodes":[{"mesh":0}],
        "buffers":[{"byteLength":60,"uri":"data:application/octet-stream;base64,AAAAAAAAAAAAAAAAAACAPwAAAAAAAAAAAAAAAAAAgD8AAAAAAAAAAAAAAAAAAIA/AAAAAAAAAAAAAIA/"}],
        "bufferViews":[{"buffer":0,"byteLength":36},{"buffer":0,"byteOffset":36,"byteLength":24}],
        "accessors":[{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},
            {"bufferView":1,"componentType":5126,"count":3,"type":"VEC2"}],
        "materials":[{"name":"Blank"},{"name":"Twin"},{"name":"Twin"},{}],
        "meshes":[{"primitives":[
            {"attributes":{"POSITION":0,"TEXCOORD_0":1},"material":0},
            {"attributes":{"POSITION":0,"TEXCOORD_0":1},"material":1},
            {"attributes":{"POSITION":0,"TEXCOORD_0":1},"material":2},
            {"attributes":{"POSITION":0,"TEXCOORD_0":1},"material":3}]}]
    }"#;
    let report = nara_import_baozi::import_with_report(
        model,
        &ImportContext::new(&meta, "test").with_source_path(&path),
    )
    .unwrap();
    let mut slots = Vec::new();
    for warning in &report.warnings {
        if let ModelImportWarning::MissingBaseColorTexture { .. } = warning {
            let slot = Diagnostic::from(warning).slot.unwrap();
            assert!(report.material_slots.contains_key(&slot));
            slots.push(slot);
        }
    }
    slots.sort();
    assert_eq!(
        slots,
        [
            "material:gltf:1",
            "material:gltf:2",
            "material:gltf:3",
            "material:name:Blank"
        ]
    );
}
