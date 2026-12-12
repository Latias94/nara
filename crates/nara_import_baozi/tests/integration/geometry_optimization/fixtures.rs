use nara_core::Vec3;
use nara_import_baozi::optimize::ConvexHull3d;

pub(super) const BOX_FACES: [[u32; 3]; 12] = [
    [0, 3, 1],
    [0, 2, 3],
    [4, 5, 7],
    [4, 7, 6],
    [0, 1, 5],
    [0, 5, 4],
    [2, 6, 7],
    [2, 7, 3],
    [0, 4, 6],
    [0, 6, 2],
    [1, 3, 7],
    [1, 7, 5],
];

pub(super) fn box_vertices(min: Vec3, max: Vec3) -> [Vec3; 8] {
    std::array::from_fn(|i| {
        Vec3::new(
            if i & 1 == 0 { min.x } else { max.x },
            if i & 2 == 0 { min.y } else { max.y },
            if i & 4 == 0 { min.z } else { max.z },
        )
    })
}

pub(super) fn contains(hull: &ConvexHull3d, point: Vec3) -> bool {
    hull.indices.as_chunks::<3>().0.iter().all(|face| {
        let [a, b, c] = face.map(|index| hull.vertices[index as usize].as_dvec3());
        let normal = (b - a).cross(c - a).normalize();
        normal.dot(point.as_dvec3() - a) <= 1e-6
    })
}

pub(super) fn grid(side: u32) -> (Vec<Vec3>, Vec<[u32; 3]>) {
    let points = (0..=side)
        .flat_map(|y| (0..=side).map(move |x| Vec3::new(x as f32, y as f32, 0.0)))
        .collect();
    let mut faces = Vec::new();
    for y in 0..side {
        for x in 0..side {
            let a = y * (side + 1) + x;
            let b = a + 1;
            let c = a + side + 1;
            let d = c + 1;
            faces.extend([[a, b, d], [a, d, c]]);
        }
    }
    (points, faces)
}
