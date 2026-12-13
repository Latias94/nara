use super::*;

fn reflect(source: &str) -> Result<String, Box<dyn Error>> {
    let module = validate_wgsl("TEST", source, Capabilities::empty())?;
    let mut symbols = GeneratedSymbols::default();
    collect_workgroup_sizes(&mut symbols, "TEST", "compute.wesl", &module)?;
    Ok(symbols.emit())
}

#[test]
fn names_constants_by_entry_and_reflects_evaluated_sizes() {
    const RASTER: &str = "@fragment fn fragment() -> @location(0) vec4f { return vec4f(1.0); }";
    assert!(reflect(RASTER).unwrap().is_empty());
    let single = format!("{RASTER}\nconst X = 4 * 2; @compute @workgroup_size(X, 3) fn run() {{}}");
    let output = reflect(&single).unwrap();
    assert!(output.contains("pub const TEST_RUN_WORKGROUP_SIZE: [u32; 3] = [8, 3, 1];"));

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
            .contains("symbol TEST_RUN_WORKGROUP_SIZE collides between compute entry run in compute.wesl and compute entry Run in compute.wesl")
    );
}

#[test]
fn generated_workgroups_share_the_shader_namespace_in_both_orders() {
    let module = validate_wgsl(
        "TEST",
        "@compute @workgroup_size(4) fn run() {}",
        Capabilities::empty(),
    )
    .unwrap();
    for shader_first in [false, true] {
        let mut symbols = GeneratedSymbols::default();
        let declare_shader = |symbols: &mut GeneratedSymbols| {
            symbols.insert(
                "TEST_RUN_WORKGROUP_SIZE".into(),
                "raster.wesl".into(),
                String::new(),
            )
        };
        let error = if shader_first {
            declare_shader(&mut symbols).unwrap();
            collect_workgroup_sizes(&mut symbols, "TEST", "compute.wesl", &module)
                .unwrap_err()
                .to_string()
        } else {
            collect_workgroup_sizes(&mut symbols, "TEST", "compute.wesl", &module).unwrap();
            declare_shader(&mut symbols).unwrap_err()
        };
        assert!(error.contains("symbol TEST_RUN_WORKGROUP_SIZE collides"));
        assert!(
            error.contains("compute entry run in compute.wesl") && error.contains("raster.wesl")
        );
    }
}
