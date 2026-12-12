use super::*;

fn reflect(source: &str) -> Result<String, Box<dyn Error>> {
    let module = validate_wgsl("TEST", source, Capabilities::empty())?;
    let mut output = String::new();
    write_workgroup_sizes(&mut output, &mut BTreeSet::new(), "TEST", &module)?;
    Ok(output)
}

#[test]
fn names_constants_by_compute_entry_count_and_reflects_evaluated_sizes() {
    const RASTER: &str = "@fragment fn fragment() -> @location(0) vec4f { return vec4f(1.0); }";
    assert!(reflect(RASTER).unwrap().is_empty());
    let single = format!("{RASTER}\nconst X = 4 * 2; @compute @workgroup_size(X, 3) fn run() {{}}");
    let output = reflect(&single).unwrap();
    assert!(output.contains("pub const TEST_WORKGROUP_SIZE: [u32; 3] = [8, 3, 1];"));
    assert!(!output.contains("TEST_RUN_WORKGROUP_SIZE"));

    let multi = format!("{single}\n@compute @workgroup_size(2, 3, 4) fn other_entry() {{}}");
    let output = reflect(&multi).unwrap();
    assert!(output.contains("pub const TEST_RUN_WORKGROUP_SIZE: [u32; 3] = [8, 3, 1];"));
    assert!(output.contains("pub const TEST_OTHER_ENTRY_WORKGROUP_SIZE: [u32; 3] = [2, 3, 4];"));
    assert!(!output.contains("TEST_WORKGROUP_SIZE"));
}

#[test]
fn rejects_overrides_and_colliding_uppercase_names() {
    let overridden = "override X: u32 = 4; @compute @workgroup_size(X) fn run() {}";
    assert!(
        reflect(overridden)
            .unwrap_err()
            .to_string()
            .contains("fixed @workgroup_size")
    );
    let colliding =
        "@compute @workgroup_size(4) fn run() {} @compute @workgroup_size(8) fn Run() {}";
    assert!(
        reflect(colliding)
            .unwrap_err()
            .to_string()
            .contains("duplicate reflected constant TEST_RUN_WORKGROUP_SIZE")
    );
}
