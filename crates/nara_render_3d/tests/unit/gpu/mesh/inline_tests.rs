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
