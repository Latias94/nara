use super::*;

pub(super) fn probe_mesh_container(
    path: &Path,
    format: &str,
    limits: &ProbeLimits,
    mut report: ProbeReport,
) -> ProbeReport {
    let mut facts = ProbeModelFacts {
        format: format.into(),
        gltf_version: None,
        scene_count: 1,
        node_count: 1,
        mesh_count: 1,
        primitive_count: 1,
        material_count: 0,
        texture_count: 0,
        skin_count: 0,
        vertex_count: 0,
        index_count: 0,
        triangle_count: 0,
        bounds_min: None,
        bounds_max: None,
        skeletons: Vec::new(),
        clips: Vec::new(),
        material_names: Vec::new(),
        companion_uris: Vec::new(),
        ..Default::default()
    };
    if format == "stl" {
        let header = match read_prefix(path, 84) {
            Ok(header) => header,
            Err(error) => {
                failure(
                    &mut report,
                    ProbeStatus::Error,
                    "nara.probe.read_error",
                    format!("Could not read STL: {error}"),
                );
                return report;
            }
        };
        if header.len() != 84 || header.starts_with(b"solid") {
            report.model = Some(facts);
            return report;
        }
        let tris = u64::from(u32::from_le_bytes(header[80..84].try_into().unwrap()));
        facts.triangle_count = tris;
        facts.vertex_count = tris.saturating_mul(3);
        if facts.vertex_count > limits.max_gltf_vertices {
            report.model = Some(facts);
            return fail_limit(
                report,
                ProbeLimitKind::GltfVertices,
                limits.max_gltf_vertices,
                Some(tris.saturating_mul(3)),
                format!(
                    "Binary STL vertex count ({}) exceeds cap ({})",
                    tris.saturating_mul(3),
                    limits.max_gltf_vertices
                ),
            );
        }
    }
    report.model = Some(facts);
    report
}
