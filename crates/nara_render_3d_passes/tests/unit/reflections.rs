use bytemuck::Zeroable;
use nara_core::{BoundingSphere, Mat4, Vec3};
use nara_ecs::{Schedule, World};
use nara_ibl_3d::{EnvironmentMap, IblCache};
use nara_render_3d_extract::camera::Projection3d;
use nara_render_core::ViewportRect;
use nara_render_data::{ReflectionCapture3d, ReflectionCaptureMode, RenderLayers};
use nara_scene::spatial::{Frustum, Transform3d, propagate_spatial_3d, register_spatial_3d};

use super::{
    CaptureRequest, Environments, Probe, ProbeBufferLayout, ProbeHeader, ProbeImage,
    ReflectionExtractor, ReflectionProbe3d, ReflectionProbeData,
};

#[test]
fn pbr_probe_buffers_match_host_sizes() {
    let module = nara_shader_build::wgsl::parse_wgsl(nara_pbr_shader::builtin::PBR()).unwrap();
    for (name, bytes) in [
        ("ProbeData", size_of::<ProbeBufferLayout>()),
        ("ProbeHeader", size_of::<ProbeHeader>()),
        ("ReflectionProbeData", size_of::<ReflectionProbeData>()),
    ] {
        let (_, ty) = module
            .types
            .iter()
            .find(|(_, ty)| ty.name.as_deref() == Some(name))
            .unwrap();
        let naga::TypeInner::Struct { span, .. } = ty.inner else {
            panic!("{name} must be a buffer struct");
        };
        assert_eq!(span as usize, bytes, "{name}");
    }
}

#[test]
fn probe_capture_orders_by_priority_size_and_entity_and_skips_singular_boxes() {
    let mut world = World::new();
    register_spatial_3d(&mut world);
    let environment = EnvironmentMap::try_equirectangular(2, 1, vec![[1.0; 3]; 2]).unwrap();
    for (x, extent, priority, scale) in [
        (-2.0, 1.5, 0, Vec3::ONE),
        (-1.0, 1.0, 0, Vec3::ONE),
        (0.0, 1.0, 0, Vec3::ONE),
        (1.0, 2.0, 1, Vec3::ONE),
        (2.0, 0.5, -1, Vec3::ONE),
        (3.0, 1.0, 2, Vec3::new(0.0, 1.0, 1.0)),
    ] {
        let mut probe = ReflectionProbe3d::new(environment.clone(), Vec3::splat(extent));
        probe.priority = priority;
        let layers = if x == 2.0 {
            RenderLayers::layer(2)
        } else {
            RenderLayers::DEFAULT
        };
        world.spawn((
            probe,
            layers,
            Transform3d {
                translation: Vec3::X * x,
                scale,
                ..Default::default()
            },
        ));
    }
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial_3d);
    spatial.run(&mut world);

    let mapping = Projection3d::default()
        .view_mapping(
            Mat4::from_translation(Vec3::Z * 6.0),
            ViewportRect::new(0, 0, 64, 64).unwrap(),
        )
        .unwrap();
    let frustum = Frustum::from_clip_matrix(mapping.world_to_clip_matrix()).unwrap();
    let mut probes = Vec::new();
    ReflectionExtractor::default().capture(
        &world,
        [
            (1, RenderLayers::DEFAULT, frustum),
            (2, RenderLayers::layer(2), frustum),
        ]
        .into_iter(),
        &mut probes,
    );
    assert_eq!(
        probes
            .iter()
            .map(|probe| (probe.bounds().0.x, probe.views()))
            .collect::<Vec<_>>(),
        [(1.0, 1), (-1.0, 1), (0.0, 1), (-2.0, 1), (2.0, 2)],
    );
}

#[test]
fn admitted_probes_keep_their_sources_and_captures_after_extraction_changes() {
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let capture = CaptureRequest::try_new(
        (world.id(), entity),
        [2.0, 0.0, 0.0],
        ReflectionCapture3d::new(ReflectionCaptureMode::RealtimeAmortized { faces_per_frame: 1 }),
    )
    .unwrap();
    let static_image = |value| {
        let map = EnvironmentMap::try_equirectangular(2, 1, vec![[value; 3]; 2]).unwrap();
        ProbeImage::Hdr(map.radiance().unwrap().clone())
    };
    let probe = |x, image| Probe {
        data: ReflectionProbeData::zeroed(),
        bounds: BoundingSphere::new(Vec3::X * x, 1.0).unwrap(),
        image,
    };
    let mut extracted = vec![
        probe(1.0, static_image(1.0)),
        probe(2.0, ProbeImage::Capture(capture)),
        probe(3.0, static_image(2.0)),
    ];
    let expected_source = extracted[0].key();
    let environments = Environments::admit(&[], &extracted, |_| None, 2, None);
    extracted.swap_remove(0);
    drop(extracted);

    assert_eq!(
        environments
            .probes()
            .map(|probe| probe.bounds().0.x)
            .collect::<Vec<_>>(),
        [1.0, 2.0],
    );
    assert!(
        environments
            .sources(|_| None)
            .map(|source| source.key())
            .eq([expected_source.clone()])
    );
    assert!(environments.captures().eq([capture]));
    let cache = IblCache::default();
    assert!(
        environments
            .ready_probes(&cache)
            .map(Probe::key)
            .eq([expected_source])
    );
}
