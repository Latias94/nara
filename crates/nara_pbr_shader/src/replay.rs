//! Collision-free entry points for replaying a material in a different pass.
/// Append a pass extension, renaming its generated prefix away from user symbols.
/// The prefix must be nonempty.
pub fn append_source(material: &str, base_prefix: &str, extension: &str) -> (String, String) {
    assert!(!base_prefix.is_empty());
    let mut prefix = base_prefix.to_owned();
    let extra = collision_suffix(material.as_bytes(), base_prefix.as_bytes());
    prefix.extend(std::iter::repeat_n('_', extra));
    let mut module = String::with_capacity(material.len() + 2 + extension.len());
    module.push_str(material);
    module.push_str("\n\n");
    let mut offset = 0;
    for (start, _) in extension.match_indices(base_prefix) {
        module.push_str(&extension[offset..start]);
        module.push_str(&prefix);
        offset = start + base_prefix.len();
    }
    module.push_str(&extension[offset..]);
    (prefix, module)
}

// A prefix may overlap itself. KMP keeps those matches without rescanning the
// material. Only the earliest match in a run of underscores can set a new maximum.
fn collision_suffix(material: &[u8], prefix: &[u8]) -> usize {
    let advance = |mut matched: usize, byte, failure: &[usize]| {
        while matched > 0 && prefix[matched] != byte {
            matched = failure[matched - 1];
        }
        matched + usize::from(prefix[matched] == byte)
    };
    let mut failure = vec![0; prefix.len()];
    for i in 1..prefix.len() {
        failure[i] = advance(failure[i - 1], prefix[i], &failure);
    }
    let mut matched = 0;
    let mut run = 0;
    let mut longest = 0;
    for &byte in material {
        if byte != b'_' {
            run = 0;
        } else if run > 0 {
            run += 1;
        }
        matched = advance(matched, byte, &failure);
        if matched == prefix.len() {
            run = run.max(1);
            matched = failure[matched - 1];
        }
        longest = longest.max(run);
    }
    longest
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
    fn replay_prefix_handles_overlap_and_long_runs() {
        for (material, base, expected) in [
            ("ababa___", "aba", "aba____"),
            ("_____", "__", "______"),
            ("user", "motion_", "motion_"),
        ] {
            assert_eq!(
                append_source(material, base, base),
                (expected.into(), format!("{material}\n\n{expected}"))
            );
        }
        let material = format!("motion{}", "_".repeat(65536));
        let (prefix, _) = append_source(&material, "motion_", "motion_vs");
        assert_eq!(prefix.len(), material.len() + 1);
    }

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
