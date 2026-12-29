use nara_asset::model::{AlphaMode, AuxVertexStream3d, MeshAuxVertex};
use nara_render_3d::material::MaterialParameters;
use nara_render_core::gpu::post_process::HdrSettings;

use super::*;

#[derive(MaterialParameters)]
struct Animation {
    #[material(id = "animation.shift")]
    shift: f32,
    #[material(id = "animation.red")]
    red: f32,
}

const ANIMATED: &str = r"
fn read_shift(output: ptr<function, f32>) {
    *output = material_parameters.shift;
}

fn displace() -> f32 {
    var shift = 0.0;
    read_shift(&shift);
    return shift;
}

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    return VertexDisplacement(vec3f(displace(), 0.0, 0.0), input.world_normal, input.world_tangent);
}

fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let alpha = select(0.0, 1.0, input.uv0.x <= material_parameters.red + 0.3);
    return SurfaceOverrideOutput(vec4f(input.base_color.rgb, alpha), input.world_normal,
        input.metallic, input.roughness, input.ao, input.emissive, input.alpha_cutoff);
}

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return vec3f(material_parameters.red, 0.18, 0.32);
}
";

#[test]
#[ignore = "requires native Vulkan"]
fn dynamic_material_parameters_reuse_gpu_slots_and_replay_submitted_vertex_displacement() {
    const WARMUP: u64 = 6;
    let mut fixture = Fixture::with_config(OffscreenRunnerConfig {
        warmup_frames: WARMUP,
        assert_zero_steady_allocations: true,
        ..Default::default()
    });
    fixture.observations.borrow_mut().capture_color = true;
    fixture.observations.borrow_mut().capture_normals = true;
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform::IDENTITY);
    fixture
        .world()
        .entity_mut(camera)
        .insert(HdrSettings::linear());
    let mesh = geometry::quad(Vec2::splat(0.6)).unwrap();
    let material = ShaderMaterial3d::from_parameters_with_options(
        ANIMATED,
        &Animation {
            shift: 0.0,
            red: 0.25,
        },
        Material3dOptions {
            tier: MaterialLayoutTier::UnlitCustom,
            vertex_bounds_padding: 0.45,
            ..Default::default()
        },
    )
    .unwrap();
    let centers = [Vec3::new(-1.25, 0.0, -4.0), Vec3::new(1.25, 0.0, -4.0)];
    let auxiliary: AuxVertexStream3d = vec![MeshAuxVertex::default(); mesh.positions().len()];
    let auxiliary = Arc::new((*mesh).clone().with_aux(Some(auxiliary)).unwrap());
    let entities: [Entity; 2] = std::array::from_fn(|index| {
        let world = fixture.world();
        let entity = spawn_mesh(
            world,
            Arc::clone([&mesh, &auxiliary][index]),
            centers[index],
        );
        world.entity_mut(entity).insert((
            material.clone(),
            StandardMaterial::default().alpha_mode(AlphaMode::Mask { cutoff: 0.5 }),
        ));
        entity
    });
    let mut harness = fixture.start();
    for _ in 0..WARMUP {
        drop(harness.frame());
    }
    let view = harness.observe(camera).view;
    let mapping = view.mapping_3d().unwrap();
    let mut previous = 0.0;
    for index in 0..=16 {
        let (shift, red) = if index % 2 == 0 {
            (0.375, 0.85)
        } else {
            (-0.3125, 0.30)
        };
        if index == 16 {
            harness.change(|world| {
                world
                    .get_mut::<ShaderMaterial3d>(entities[0])
                    .unwrap()
                    .set_parameters(&Animation {
                        shift: -0.40,
                        red: 0.05,
                    })
                    .unwrap();
            });
            harness.observations.borrow_mut().reject_frame = true;
            assert!(matches!(
                harness.runner.step(STEP),
                Err(OffscreenRunnerError::Gpu(WgpuRenderError::InvalidTarget(
                    "motion test rejected frame"
                )))
            ));
            // Aborting a submission retires its transient attachments. Still check that
            // the material buffers and bind groups survive and replay the submitted pose.
            // The rejected frame bypassed OffscreenRunner's normal submission wait.
            nara_render_core::gpu::poll_gpu(
                harness.runner.renderer().context(),
                None,
                Duration::from_secs(10),
            )
            .unwrap();
            harness.runner.renderer_mut().poll_gpu().unwrap();
            harness.runner.warm_up_again(1);
        }
        harness.change(|world| {
            for (&entity, direction) in entities.iter().zip([1.0, -1.0]) {
                world
                    .get_mut::<ShaderMaterial3d>(entity)
                    .unwrap()
                    .set_parameters(&Animation {
                        shift: direction * shift,
                        red,
                    })
                    .unwrap();
            }
        });
        let output = harness.frame();
        assert_eq!(output.report.work.created_buffer_calls, 0, "frame {index}");
        assert_eq!(
            output.report.work.created_geometry_bind_group_calls, 0,
            "frame {index}"
        );
        let pixels = harness.readback();
        for (center, direction) in centers.into_iter().zip([1.0, -1.0]) {
            let current_uv = projected(mapping, center + Vec3::X * (direction * shift));
            let previous_uv = projected(mapping, center + Vec3::X * (direction * previous));
            let column = (current_uv.x * EXTENT.width as f32) as u32;
            let row = EXTENT.height / 2;
            let (velocity, depth) = pixels.at(column, row);
            assert!(depth > 0.0, "animated mesh missing at {column}, {row}");
            let expected = current_uv - previous_uv;
            assert!(expected.x.abs() > 0.05);
            assert_velocity(velocity, expected, view.viewport);
            super::assert_half(velocity.x, expected.x);
            super::assert_half(velocity.y, expected.y);
            assert_eq!(
                pixels.normal.as_ref().unwrap()[(row * EXTENT.width + column) as usize],
                [0.0, 0.0, 1.0, 1.0]
            );
            let color = pixels.color.as_ref().unwrap()[(row * EXTENT.width + column) as usize];
            assert!((color[0] - red).abs() < 0.01, "frame {index}: {color:?}");

            let edge = projected(mapping, center + Vec3::X * (direction * shift + 0.20));
            let edge_column = (edge.x * EXTENT.width as f32) as u32;
            let (edge_velocity, edge_depth) = pixels.at(edge_column, row);
            if red > 0.5 {
                assert!(edge_depth > 0.0, "current mask dropped a covered pixel");
                assert_velocity(edge_velocity, expected, view.viewport);
            } else {
                assert_eq!(edge_depth, 0.0, "current mask retained a cutout pixel");
            }
        }
        if index == 15 {
            pixels.capture("dynamic-material-motion", MsaaSamples::Off);
        }
        previous = shift;
    }
    harness.runner.renderer_mut().check_errors().unwrap();
}
