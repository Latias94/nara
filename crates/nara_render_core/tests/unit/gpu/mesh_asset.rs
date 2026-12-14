use super::*;

#[test]
fn wireframe_deduplicates_undirected_edges_across_active_submeshes() {
    let indices = [0u16, 1, 2, 4, 5, 6, 2, 1, 3, 3, 3, 3];
    let edges = triangle_edges(&indices, [0..3, 6..12].into_iter()).unwrap();
    assert_eq!(edges, [[0, 1], [0, 2], [1, 2], [1, 3], [2, 3]]);
}

#[test]
fn wireframe_keeps_sequential_triangle_indices_in_the_original_vertex_order() {
    let indices = [0u32, 1, 2, 3, 4, 5];
    let edges = triangle_edges(&indices, std::iter::once(0..6)).unwrap();
    assert_eq!(edges, [[0, 1], [0, 2], [1, 2], [3, 4], [3, 5], [4, 5]]);
}

#[test]
fn auxiliary_vertex_packing_preserves_float_and_integer_lanes_and_base_streams() {
    use nara_asset::model::MeshAttributes;

    let aux = MeshAuxVertex {
        geo_normal: [0.0, -1.0, 0.0],
        thickness: 0.25,
        wind_bend_weight: 0.5,
        wind_tip_weight: 0.75,
        wind_phase: 1.25,
        accumulation_weight: 1.0,
        cluster_id: u32::MAX,
        part_flags: 0x8000_0000,
    };
    let packed = AuxVertex::from(&aux);
    let bytes = bytemuck::bytes_of(&packed);
    assert_eq!(AuxVertex::BUFFER_SLOT, 2);
    assert_eq!(AuxVertex::LAYOUT.array_stride, 40);
    assert_eq!(AuxVertex::LAYOUT.step_mode, wgpu::VertexStepMode::Vertex);
    assert_eq!(
        AuxVertex::LAYOUT.attributes,
        wgpu::vertex_attr_array![9 => Float32x4, 10 => Float32x4, 11 => Uint32x2]
    );
    assert_eq!(
        bytemuck::cast_slice::<_, f32>(&bytes[..32]),
        [0.0, -1.0, 0.0, 0.25, 0.5, 0.75, 1.25, 1.0]
    );
    assert_eq!(
        bytemuck::cast_slice::<_, u32>(&bytes[32..]),
        [u32::MAX, 0x8000_0000]
    );
    let plain = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            tex_coords_1: Some(vec![Vec2::new(0.1, 0.7); 3]),
            ..Default::default()
        },
    )
    .unwrap();
    let mesh = plain.clone().with_aux(Some(vec![aux; 3])).unwrap();
    let mut without = Vec::new();
    let mut with = Vec::new();
    pack_vertices(&plain, &mut without);
    pack_vertices(&mesh, &mut with);
    let stock = mesh_upload(&plain, &without);
    let expanded = mesh_upload(&mesh, &with);
    assert_eq!(stock.vertices, expanded.vertices);
    assert_eq!(with[0].uv1, [0.1, 0.7]);
    assert!(stock.aux.is_none());
    assert_eq!(expanded.aux, Some([aux; 3].as_slice()));
}
