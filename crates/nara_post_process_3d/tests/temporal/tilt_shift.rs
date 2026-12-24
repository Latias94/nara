use super::*;
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, Resource};
use nara_render_data::{
    AtmosphereSet, AtmosphereSettings, TiltShiftHook, ViewVolumeWeights, VolumeObserver,
    VolumeWeight,
};

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn dof_tilt_keeps_a_rotated_chart_sharp_across_projections() {
    let mut builder = fixture();
    let target = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let eye = world
        .spawn((camera(target, ORTHOGRAPHIC), HdrSettings::linear()))
        .id();
    let pitch = 0.45;
    let settings = DepthOfFieldSettings {
        focus_distance: 4.0,
        aperture_f_stop: 0.5,
        focal_length_mm: 800.0,
        tilt_angle_radians: pitch,
        ..Default::default()
    };
    // The strips lie in one physical plane. Even at a fixed depth their screen
    // slopes and spacing change as the lens changes.
    for i in -32..=32 {
        world.spawn((
            Mesh3d::from_mesh(geometry::quad(Vec2::new(0.08, 12.0)).unwrap()),
            Transform {
                rotation: Quat::from_rotation_x(pitch),
                ..Transform::from_xyz(i as f32 * 0.16, 0.0, -settings.focus_distance)
            },
            StandardMaterial::unlit(Color::WHITE),
        ));
    }
    let mut runner = builder.start().unwrap();
    for (name, projection) in [
        (
            "narrow",
            CameraProjection::Perspective {
                fov_y: 0.5,
                near: 0.1,
                far: None,
            },
        ),
        (
            "wide",
            CameraProjection::Perspective {
                fov_y: 1.25,
                near: 0.1,
                far: Some(60.0),
            },
        ),
        ("ortho", ORTHOGRAPHIC),
        (
            "zoom",
            CameraProjection::Orthographic {
                zoom: 2.0,
                height: 4.0,
                near: 0.1,
                far: 40.0,
            },
        ),
    ] {
        change(&mut runner, |world| {
            world.get_mut::<Camera>(eye).unwrap().projection = projection;
            world.entity_mut(eye).remove::<DepthOfFieldSettings>();
        });
        let output = frame(&mut runner);
        let sharp = Pixels::read(&runner, &output, target);
        let mut render = |tilt_angle_radians| {
            change(&mut runner, |world| {
                world.entity_mut(eye).insert(DepthOfFieldSettings {
                    tilt_angle_radians,
                    ..settings
                });
            });
            let output = frame(&mut runner);
            Pixels::read(&runner, &output, target)
        };
        let flat = render(0.0);
        let tilted = render(pitch);
        tilted.capture(&format!("dof-plane-{name}"));
        for rows in [8..36, 108..136] {
            let mut softened = 0;
            for y in rows {
                for x in 12..180 {
                    let reference = sharp.at(x, y);
                    assert_eq!(reference, tilted.at(x, y), "{name} at {x},{y}");
                    softened += usize::from(reference[0].abs_diff(flat.at(x, y)[0]) > 10);
                }
            }
            assert!(
                softened > 200,
                "{name}: flat focus changed only {softened} pixels"
            );
        }
    }
}

#[derive(Resource)]
struct Weight(f32);

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn dof_volume_weight_and_asymmetric_focus_sweep_have_no_blur_cliff() {
    let mut builder = fixture();
    let target = builder.primary_image();
    let app = builder.app_mut();
    let world = app.world_mut().unwrap();
    let volume = world
        .spawn(AtmosphereSettings {
            tilt_shift: Some(TiltShiftHook::default()),
            ..Default::default()
        })
        .id();
    world.insert_resource(Weight(0.0));
    world.spawn((
        camera(target, ORTHOGRAPHIC),
        HdrSettings::linear(),
        DepthOfFieldSettings {
            focus_distance: 4.0,
            focal_length_mm: 100.0,
            aperture_f_stop: 1.0,
            near_blur_scale: 0.0,
            far_blur_scale: 1.0,
            max_blur_px: 16.0,
            ..Default::default()
        },
    ));
    let stripe = world
        .spawn((
            Mesh3d::from_mesh(geometry::quad(Vec2::new(0.11, 4.0)).unwrap()),
            Transform::from_xyz(0.0, 0.0, -4.0),
            StandardMaterial::unlit(Color::WHITE),
        ))
        .id();
    app.add_systems(
        nara_app::CoreStage::Extract,
        (move |views: Res<nara_render_core::ExtractedViews>,
               weight: Res<Weight>,
               mut weights: ResMut<ViewVolumeWeights>| {
            let generation = weights.generation() + 1;
            weights.begin(generation);
            for view in views.as_slice() {
                weights.insert(
                    view.id,
                    VolumeObserver::Eye {
                        position: Vec3::ZERO,
                        exempt: false,
                    },
                    vec![VolumeWeight {
                        entity: volume,
                        priority: 0,
                        weight: weight.0,
                    }],
                );
            }
        })
        .in_set(AtmosphereSet::Weights),
    )
    .unwrap();
    let mut runner = builder.start().unwrap();
    let mut render = |weight, depth: f32| {
        change(&mut runner, |world| {
            world.resource_mut::<Weight>().0 = weight;
            world.get_mut::<Transform>(stripe).unwrap().translation.z = -depth;
        });
        let output = frame(&mut runner);
        Pixels::read(&runner, &output, target)
    };
    let [off, entering, half, full] = [0.0, 0.001, 0.5, 1.0].map(|w| render(w, 4.0));
    // The 0.016 px CoC stays below the composite's half-pixel threshold.
    assert_eq!(off.rgb_difference(&entering), 0);
    let [a, b, c] = [&off, &half, &full].map(|img| img.at(96, 12)[0]);
    assert!(a > b && b > c, "stripe intensities {a}/{b}/{c}");
    full.capture("dof-volume-full");
    // The bottom band has zero near scale. Cross both signs and the former
    // 0.001 px threshold (thin-lens radius scale is about 6.84 px).
    for depth in [3.998, 3.9995, 4.0, 4.0005, 4.0007, 4.002] {
        let image = render(1.0, depth);
        for y in [12, 132] {
            for x in 76..116 {
                assert!(
                    image.at(x, y)[0].abs_diff(full.at(x, y)[0]) <= 1,
                    "{depth} at {x},{y}"
                );
            }
        }
    }
}
