#[test]
fn webgpu_core_hydrology_layout() {
    nara_render_3d::assert_webgpu_core_layout(
        "Hydrology field",
        &[&super::hydrology_layout_entries()],
    );
}
