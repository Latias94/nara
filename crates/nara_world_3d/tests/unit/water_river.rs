use nara_scene::WorldOriginOffset3d;

use super::*;

#[test]
fn river_ribbon_keeps_its_submeter_sections_after_rebase() {
    let width = 0.25;
    let mut river = River3d {
        points: [Vec3::ZERO, Vec3::new(2.0, 1.0, 8.0)]
            .map(|position| RiverControlPoint3d {
                position,
                half_width: width,
                ..Default::default()
            })
            .to_vec(),
        ..Default::default()
    };
    let near = RiverRibbon::new(&river).unwrap();
    let translation = Vec3::new((1_u32 << 24) as f32, 256.0, -((1_u32 << 24) as f32));
    let origin = WorldOriginOffset3d {
        accumulated_offset: translation.as_dvec3().to_array(),
        ..Default::default()
    };
    for point in &mut river.points {
        point.position += translation;
    }
    let distant = RiverRibbon::new(&river).unwrap();
    assert_eq!(origin.world_f64_to_local(distant.anchor), Vec3::ZERO);
    assert_eq!(distant.indices, near.indices);
    let (stations, remainder) = distant
        .vertices
        .as_chunks::<{ CROSS_SECTIONS as usize + 1 }>();
    assert!(remainder.is_empty());
    assert!(stations.len() > 2);
    for station in stations {
        let first = Vec3::from_array(station[0].position);
        let last = Vec3::from_array(station.last().unwrap().position);
        assert!((first.distance(last) - 2.0 * width).abs() < 1.0e-6);
    }
    for (near, distant) in near.vertices.iter().zip(distant.vertices) {
        assert_eq!(near.position, distant.position);
        assert_eq!(near.uv, distant.uv);
    }
}
