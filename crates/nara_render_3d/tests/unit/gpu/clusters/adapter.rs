use super::*;

#[test]
fn pack_reports_renderer_capacity_for_an_undersized_binding() {
    assert!(matches!(
        ClusterLists::default().pack(std::iter::empty(), 0),
        Err(WgpuRenderError::Capacity("3D cluster lists"))
    ));
}

#[test]
fn pack_view_reports_renderer_capacity_when_only_one_table_fits() {
    let mut lists = ClusterLists::default();
    let one_table = std::mem::size_of_val(lists.pack(std::iter::empty(), u64::MAX).unwrap()) as u64;
    assert!(matches!(
        lists.pack_view(
            Some(std::iter::empty()),
            Some(std::iter::empty()),
            one_table
        ),
        Err(WgpuRenderError::Capacity("3D cluster lists"))
    ));
}
