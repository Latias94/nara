//! Collision-free entry points for replaying a material in a different pass.
/// Append a pass extension, renaming its generated prefix away from user symbols.
/// The prefix must be nonempty.
pub fn append_source(material: &str, base_prefix: &str, extension: &str) -> (String, String) {
    assert!(!base_prefix.is_empty());
    let mut prefix = base_prefix.to_owned();
    while material.contains(&prefix) {
        prefix.push('_');
    }
    let extension = extension.replace(base_prefix, &prefix);
    (prefix, format!("{material}\n\n{extension}"))
}

/// Select the entry point matching the draw's instance and auxiliary vertex streams.
pub fn vertex_entry(vertex: &str, indirect: bool, has_aux: bool) -> &str {
    match (vertex, indirect, has_aux) {
        ("vs_mesh", true, true) => "vs_mesh_indirect_aux",
        ("vs_mesh", true, false) => "vs_mesh_indirect",
        ("vs_mesh", false, true) => "vs_mesh_aux",
        ("vs_shadow", true, true) => "vs_shadow_indirect_aux",
        ("vs_shadow", true, false) => "vs_shadow_indirect",
        ("vs_shadow", false, true) => "vs_shadow_aux",
        ("vs", true, true) => "vs_indirect_aux",
        ("vs", true, false) => "vs_indirect",
        ("vs", false, true) => "vs_aux",
        _ => vertex,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_replay_keeps_user_symbols_and_redirects_indirect_aux() {
        let source = "const nara_motion__user = 0u;";
        let (prefix, module) = append_source(
            source,
            "nara_motion_",
            "fn nara_motion_vs_indirect_aux() {}",
        );
        assert_eq!(prefix, "nara_motion___");
        assert!(module.starts_with(source));
        assert!(module.ends_with(&format!(
            "fn {prefix}{}() {{}}",
            vertex_entry("vs", true, true)
        )));
        assert_eq!(vertex_entry("vs_shadow", false, true), "vs_shadow_aux");
        assert_eq!(vertex_entry("vs_mesh", true, false), "vs_mesh_indirect");
        assert_eq!(vertex_entry("vs_sky", false, false), "vs_sky");
    }
}
