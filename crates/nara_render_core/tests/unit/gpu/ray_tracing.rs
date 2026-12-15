use super::*;
use wgpu::{Backend as B, Features as F};

#[test]
fn optional_rt_requires_a_native_query_adapter_and_usable_limits() {
    let limits = wgpu::Limits {
        max_blas_geometry_count: 31,
        max_tlas_instance_count: 1024,
        max_blas_primitive_count: 100,
        ..Default::default()
    };
    let query = F::EXPERIMENTAL_RAY_QUERY;
    let pipeline = F::EXPERIMENTAL_RAY_TRACING_PIPELINES;
    let caps = |backend, features| RayTracingCapabilities::from_adapter(backend, features, &limits);
    for backend in [B::BrowserWebGpu, B::Gl, B::Noop] {
        assert_eq!(
            caps(backend, query | pipeline),
            RayTracingCapabilities::default()
        );
    }
    assert_eq!(caps(B::Vulkan, pipeline), RayTracingCapabilities::default());
    assert!(!caps(B::Vulkan, query).ray_tracing_pipeline);
    assert_eq!(
        caps(B::Vulkan, query | pipeline),
        RayTracingCapabilities {
            supported: true,
            ray_query: true,
            ray_tracing_pipeline: true,
            max_blas_geometry_count: 31,
            max_tlas_instance_count: 1024
        }
    );
    assert!(
        !RayTracingCapabilities::from_adapter(B::Metal, query, &wgpu::Limits::default()).supported
    );
    let requirements = super::super::GpuDeviceRequirements::default();
    assert!(!requirements.required_features.intersects(query | pipeline));
    let l = requirements.required_limits;
    assert_eq!(
        (
            l.max_sampled_textures_per_shader_stage,
            l.max_samplers_per_shader_stage,
            l.max_storage_buffers_per_shader_stage
        ),
        (16, 16, 8)
    );
}

#[test]
fn zero_rt_limits_disable_both_capability_flags() {
    let features = F::EXPERIMENTAL_RAY_QUERY | F::EXPERIMENTAL_RAY_TRACING_PIPELINES;
    for (geometries, instances, primitives) in [(0, 1, 1), (1, 0, 1), (1, 1, 0)] {
        let limits = wgpu::Limits {
            max_blas_geometry_count: geometries,
            max_tlas_instance_count: instances,
            max_blas_primitive_count: primitives,
            ..Default::default()
        };
        assert_eq!(
            RayTracingCapabilities::from_adapter(B::Vulkan, features, &limits),
            RayTracingCapabilities {
                max_blas_geometry_count: geometries,
                max_tlas_instance_count: instances,
                ..Default::default()
            }
        );
    }
}

#[test]
fn blas_and_tlas_validate_triangle_bounds_transform_mask_and_flags() {
    let geometry = BlasGeometryDesc::new(4, &[0, 1, 2, 1, 3, 2], BlasGeometryDesc::OPAQUE).unwrap();
    assert_eq!(
        (
            geometry.vertex_count(),
            geometry.index_count(),
            geometry.triangle_count(),
            geometry.flags()
        ),
        (4, 6, 2, 1)
    );
    for indices in [&[][..], &[0, 1], &[0, 1, 3], &[1, 0, u32::MAX]] {
        assert!(BlasGeometryDesc::new(3, indices, 0).is_err());
    }
    assert!(BlasGeometryDesc::new(0, &[0, 1, 2], 0).is_err());
    assert!(BlasGeometryDesc::new(3, &[0, 1, 2], 4).is_err());
    let transform = [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]];
    let instance = TlasInstanceDesc::new(transform, 255, TlasInstanceDesc::FLIP_FACING).unwrap();
    assert_eq!(
        (instance.transform(), instance.mask(), instance.flags()),
        (transform, 255, 2)
    );
    for (mask, flags) in [(0, 0), (1, 12), (1, 16)] {
        assert!(TlasInstanceDesc::new(transform, mask, flags).is_err());
    }
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut invalid = transform;
        invalid[2][3] = value;
        assert!(TlasInstanceDesc::new(invalid, 1, 0).is_err());
    }
}
