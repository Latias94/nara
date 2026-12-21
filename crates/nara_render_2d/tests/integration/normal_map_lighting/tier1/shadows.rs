use nara_core::{Color, Vec2};
use nara_render_2d::lighting::{LightOccluder2d, LightShadow2d, PointLight2d, TilemapOccluder2d};
use nara_render_2d::tilemap::{TileCell, TileCoord, TileDefinition, TileIndex, Tilemap};
use nara_render_core::gpu::GpuFeatureTier;
use nara_render_data::{
    DirectionalLight2d, LightBlendMode2d, LightInfluence2d, LightOccluderOptions2d,
    LightReceiver2d, LightTransmittance2d, LightingRaster2d, LightingSnap2d, LocalLightOptics2d,
    SelfShadow2d,
};
use nara_scene::spatial::Transform;

use super::{HdrFrame, PIXEL_CENTER, Probe, TOLERANCE, assert_pixel, finish, rectangle, scene};

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn jfa_captures_a_thin_wall_in_the_texel_snapped_fringe() {
    let (mut app, image, _) = scene(Color::BLACK);
    let world = app.world_mut().unwrap();
    let receiver = PIXEL_CENTER + Vec2::X * 4.0;
    rectangle(world, receiver, Vec2::splat(0.5), Color::WHITE);
    world.spawn((
        PointLight2d {
            radius: 8.0,
            intensity: 1.0,
            ..Default::default()
        },
        Transform::from_xy(6.742, receiver.y),
    ));
    // Keep a second caster present so the field would also be used with the wall missing.
    world.spawn((
        LightOccluder2d::rect(Vec2::splat(0.1)),
        Transform::from_xy(5.0, 0.7),
    ));
    // At this viewport size the unsnapped right edge is 6.72 and the snapped edge is >6.744.
    let wall = world
        .spawn((
            LightOccluder2d::rect(Vec2::new(0.004, 0.4)),
            Transform::from_xy(6.734, receiver.y),
        ))
        .id();
    let mut probe = Probe::new(app, image);
    assert_pixel(
        HdrFrame::read(&mut probe).at(receiver),
        [0.0, 0.0, 0.0, 1.0],
        TOLERANCE,
        "thin wall between the nominal and snapped field edges",
    );
    probe.edit(|world| assert!(world.despawn(wall)));
    assert!(HdrFrame::read(&mut probe).at(receiver)[0] > 0.4);
    finish(probe);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn soft_shadow_aperture_overhang_queries_geometry_outside_the_field() {
    let (mut app, image, _) = scene(Color::BLACK);
    let world = app.world_mut().unwrap();
    let receiver = PIXEL_CENTER + Vec2::Y * 3.5;
    rectangle(world, receiver, Vec2::splat(0.5), Color::WHITE);
    let light = receiver + Vec2::splat(2.0);
    world.spawn((
        PointLight2d {
            radius: 8.0,
            intensity: 1.0,
            ..Default::default()
        },
        LightShadow2d {
            source_radius: 0.9,
            ..Default::default()
        },
        Transform::from_translation(light.extend(0.0)),
    ));
    world.spawn((
        LightOccluder2d::rect(Vec2::splat(0.1)),
        Transform::from_xy(2.5, 3.3),
    ));
    let wall = world
        .spawn((
            LightOccluder2d::rect(Vec2::new(0.14, 0.04)),
            Transform::from_xy(1.25, 5.85),
        ))
        .id();
    let mut probe = Probe::new(app, image);
    let full = (1.0 - receiver.distance(light) / 8.0).powi(2);
    // The wall lies above the field. It intersects the topmost of five aperture rays.
    let partial = 0.8 * full;
    assert_pixel(
        HdrFrame::read(&mut probe).at(receiver),
        [partial, partial, partial, 1.0],
        TOLERANCE,
        "one aperture ray is blocked outside the JFA field",
    );
    probe.edit(|world| assert!(world.despawn(wall)));
    assert_pixel(
        HdrFrame::read(&mut probe).at(receiver),
        [full, full, full, 1.0],
        TOLERANCE,
        "unobstructed aperture",
    );
    finish(probe);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn zero_length_snapped_jfa_ray_samples_the_starting_cell() {
    let (mut app, image, camera) = scene(Color::BLACK);
    let world = app.world_mut().unwrap();
    world.entity_mut(camera).insert(LightingRaster2d {
        snap: LightingSnap2d::WorldTexel {
            size: 1.0,
            origin: Vec2::splat(-0.5),
        },
        ..Default::default()
    });
    rectangle(world, Vec2::ZERO, Vec2::splat(2.0), Color::WHITE);
    let source = world
        .spawn(PointLight2d {
            intensity: 0.8,
            ..Default::default()
        })
        .id();
    let wall = world.spawn(LightOccluder2d::rect(Vec2::ONE)).id();
    let mut probe = Probe::new(app, image);
    for radius in [0.0, 0.4] {
        probe.edit(|world| {
            world.entity_mut(source).insert(LightShadow2d {
                source_radius: radius,
                ..Default::default()
            });
        });
        assert_pixel(
            HdrFrame::read(&mut probe).at(PIXEL_CENTER),
            [0.0, 0.0, 0.0, 1.0],
            TOLERANCE,
            "the coincident light lies inside an opaque shadow cell",
        );
    }
    probe.edit(|world| assert!(world.despawn(wall)));
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        [0.8, 0.8, 0.8, 1.0],
        TOLERANCE,
        "the same snapped point with the caster removed",
    );
    finish(probe);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn rotated_singular_rect_and_tile_casters_cast_no_shadow() {
    let (mut app, image, _) = scene(Color::BLACK);
    let world = app.world_mut().unwrap();
    let receiver = PIXEL_CENTER + Vec2::X * 2.0;
    let light = PIXEL_CENTER - Vec2::X * 2.0;
    rectangle(world, receiver, Vec2::splat(0.5), Color::WHITE);
    world.spawn((
        PointLight2d {
            intensity: 1.0,
            radius: 10.0,
            ..Default::default()
        },
        Transform::from_translation(light.extend(0.0)),
    ));
    let transform = Transform {
        scale: Vec2::new(0.0, 2.0).extend(1.0),
        rotation: nara_core::Quat::from_rotation_z(std::f32::consts::FRAC_PI_4),
        translation: Vec2::new(0.0, -0.45).extend(0.0),
        ..Default::default()
    };
    world.spawn((LightOccluder2d::rect(Vec2::ONE), transform));
    let mut tilemap = Tilemap::new(Vec2::ONE);
    tilemap.set_tile_definitions(&[TileDefinition {
        solid: true,
        ..Default::default()
    }]);
    tilemap.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
    world.spawn((TilemapOccluder2d::default(), tilemap, transform));
    let mut probe = Probe::new(app, image);
    assert_pixel(
        HdrFrame::read(&mut probe).at(receiver),
        [0.36, 0.36, 0.36, 1.0],
        TOLERANCE,
        "both collapsed rotated contours contribute zero occlusion",
    );
    finish(probe);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn extreme_camera_shear_uses_geometric_shadows_instead_of_aliasing_a_receiver() {
    use glam::{DAffine3, DMat3, DVec3};
    use nara_render_2d::lighting::{Lighting2d, LightingDefaults2d};
    use nara_render_core::{Extent2d, PostProcessMode, RenderImage2d, RenderImagePacket};
    use nara_scene::spatial::SpatialAffineOverride;

    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(32, 32).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    for tier in [None, Some(GpuFeatureTier::DownlevelNoCompute)] {
        let (mut app, camera) = crate::normal_map_lighting::fixture_for(image, 2.0);
        let world = app.world_mut().unwrap();
        world.insert_resource(LightingDefaults2d(Lighting2d {
            ambient: Color::BLACK,
        }));
        world
            .entity_mut(camera)
            .insert(SpatialAffineOverride(DAffine3 {
                matrix3: DMat3::from_cols(
                    DVec3::new(1.0, 1.0, 0.0),
                    DVec3::new(1.0, 1.125, 0.0),
                    DVec3::Z,
                ),
                translation: DVec3::ZERO,
            }));
        let receiver = Vec2::new(0.0625, 0.01953125);
        rectangle(world, receiver, Vec2::splat(0.1), Color::WHITE);
        world.spawn((
            PointLight2d::default().with_radius(1.0),
            Transform::from_translation((receiver + Vec2::splat(0.25)).extend(0.0)),
        ));
        let blocker = world
            .spawn((
                LightOccluder2d::rect(Vec2::splat(0.002)),
                Transform::from_xy(0.04375, 0.04375),
            ))
            .id();
        let mut probe = Probe::with_tier(app, image, tier);
        let red = |probe: &mut Probe| probe.frame().0[(21 * 32 + 22) * 4];
        assert!(
            red(&mut probe) > 125,
            "the nearby blocker misses the actual ray"
        );
        probe.edit(|world| {
            world
                .get_mut::<Transform>(blocker)
                .unwrap()
                .set_xy(receiver + Vec2::splat(0.125))
        });
        assert_eq!(red(&mut probe), 0);
        finish(probe);
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn owner_exclusion_continues_through_overlapping_foreign_geometry() {
    selective_shadows(None);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn forced_no_compute_evaluates_hard_geometry_shadows_and_masks() {
    selective_shadows(Some(GpuFeatureTier::DownlevelNoCompute));
}

fn selective_shadows(tier: Option<GpuFeatureTier>) {
    const AMBIENT: f32 = 0.035;
    const WALL: Vec2 = Vec2::new(0.575, -0.025);
    const THIRD: Vec2 = Vec2::new(2.425, -0.025);
    const LIGHT: Vec2 = Vec2::new(-2.975, -0.025);
    let (mut app, image, camera) = scene(Color::rgb(AMBIENT, AMBIENT, AMBIENT));
    let world = app.world_mut().unwrap();
    let wall = rectangle(world, Vec2::ZERO, Vec2::new(1.6, 1.8), Color::WHITE);
    let caster = LightOccluder2d::rect(Vec2::new(1.6, 1.8));
    let options = LightOccluderOptions2d {
        occluder_mask: 0b0010,
        self_shadow: SelfShadow2d::ExcludeOwner,
        trim_scale: 0.5,
        ..Default::default()
    };
    // Both probes lie beyond the trimmed contour. The first belongs to the wall's draw owner.
    world
        .entity_mut(wall)
        .insert((caster, options, LightReceiver2d::default()));
    let third = rectangle(world, THIRD, Vec2::splat(0.9), Color::WHITE);
    world.entity_mut(third).insert(LightReceiver2d::default());
    let light = world
        .spawn((
            PointLight2d {
                color: Color::WHITE,
                intensity: 1.0,
                radius: 10.0,
            },
            LightShadow2d::default(),
            LightInfluence2d {
                shadow_cull_mask: 0b0010,
                ..Default::default()
            },
            LocalLightOptics2d {
                height: Some(4.0),
                ..Default::default()
            },
            Transform::from_translation(LIGHT.extend(0.0)),
        ))
        .id();

    let mut probe = Probe::with_tier(app, image, tier);
    if tier.is_some() {
        assert!(!probe.renderer.context().capabilities().compute_shaders);
    }
    let shadowed = [AMBIENT, AMBIENT, AMBIENT, 1.0];
    let illuminated = |position: Vec2| {
        let value = AMBIENT + (1.0 - position.distance(LIGHT) / 10.0).powi(2);
        [value, value, value, 1.0]
    };

    let frame = HdrFrame::read(&mut probe);
    assert_pixel(
        frame.at(WALL),
        illuminated(WALL),
        TOLERANCE,
        "own caster excluded",
    );
    assert_pixel(
        frame.at(THIRD),
        shadowed,
        TOLERANCE,
        "wall shadows another draw",
    );

    let mut foreign = None;
    probe.edit(|world| {
        foreign = Some(
            world
                .spawn((caster, options, Transform::from_xy(0.04, 0.0)))
                .id(),
        );
    });
    let foreign = foreign.unwrap();
    let frame = HdrFrame::read(&mut probe);
    assert_pixel(
        frame.at(WALL),
        shadowed,
        TOLERANCE,
        "overlapping foreign caster blocks the wall",
    );
    assert_pixel(
        frame.at(THIRD),
        shadowed,
        TOLERANCE,
        "foreign caster also blocks the other draw",
    );

    probe.edit(|world| {
        world
            .get_mut::<LightOccluderOptions2d>(foreign)
            .unwrap()
            .occluder_mask = 0b0100;
    });
    let frame = HdrFrame::read(&mut probe);
    assert_pixel(
        frame.at(WALL),
        illuminated(WALL),
        TOLERANCE,
        "foreign caster culled by mask",
    );
    assert_pixel(
        frame.at(THIRD),
        shadowed,
        TOLERANCE,
        "matching caster still blocks",
    );

    probe.edit(|world| {
        world
            .get_mut::<LightInfluence2d>(light)
            .unwrap()
            .shadow_cull_mask = 0b1000;
    });
    let frame = HdrFrame::read(&mut probe);
    assert_pixel(
        frame.at(THIRD),
        illuminated(THIRD),
        TOLERANCE,
        "all casters culled by light mask",
    );

    probe.edit(|world| {
        world
            .get_mut::<LightInfluence2d>(light)
            .unwrap()
            .shadow_cull_mask = 0b0010;
        world
            .get_mut::<LightReceiver2d>(third)
            .unwrap()
            .receives_shadows = false;
    });
    let frame = HdrFrame::read(&mut probe);
    assert_pixel(
        frame.at(THIRD),
        illuminated(THIRD),
        TOLERANCE,
        "receiver bypasses shadows",
    );

    probe.edit(|world| {
        world
            .get_mut::<LightReceiver2d>(third)
            .unwrap()
            .receives_shadows = true;
        world.get_mut::<LightOccluderOptions2d>(wall).unwrap().top = Some(2.5);
    });
    let frame = HdrFrame::read(&mut probe);
    assert_pixel(
        frame.at(THIRD),
        shadowed,
        TOLERANCE,
        "low receiver ray intersects finite wall",
    );

    probe.edit(|world| world.get_mut::<LightReceiver2d>(third).unwrap().height = 3.0);
    let frame = HdrFrame::read(&mut probe);
    assert_pixel(
        frame.at(THIRD),
        illuminated(THIRD),
        TOLERANCE,
        "raised receiver ray clears finite wall",
    );

    probe.edit(|world| {
        world.entity_mut(camera).insert(LightingRaster2d {
            snap: LightingSnap2d::WorldTexel {
                size: 1.0,
                origin: Vec2::splat(-0.5),
            },
            ..Default::default()
        });
        world
            .get_mut::<Transform>(light)
            .unwrap()
            .set_xy(Vec2::ZERO);
        let mut foreign = world.get_mut::<LightOccluderOptions2d>(foreign).unwrap();
        foreign.occluder_mask = 0b0010;
        foreign.top = Some(2.5);
    });
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        shadowed,
        TOLERANCE,
        "vertical ray intersects the overlapping foreign caster",
    );
    probe.edit(|world| world.get_mut::<LightReceiver2d>(wall).unwrap().height = 3.0);
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        [1.0 + AMBIENT, 1.0 + AMBIENT, 1.0 + AMBIENT, 1.0],
        TOLERANCE,
        "vertical ray clears the caster above its top",
    );
    finish(probe);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn geometry_shadow_multiplies_rgb_transmittance_over_actual_thickness() {
    let (mut app, image, _) = scene(Color::BLACK);
    let point = Vec2::new(2.525, -0.025);
    let world = app.world_mut().unwrap();
    let receiver = rectangle(world, point, Vec2::ONE, Color::WHITE);
    world
        .entity_mut(receiver)
        .insert(LightReceiver2d::default());
    let sun = world
        .spawn(DirectionalLight2d {
            direction: Vec2::X,
            intensity: 0.8,
            elevation: 0.0,
            shadow_distance: 7.0,
            ..Default::default()
        })
        .id();
    let first = world
        .spawn((
            LightOccluder2d::rect(Vec2::new(0.5, 2.0)),
            Transform::from_xy(-0.5, 0.0),
            LightTransmittance2d {
                opacity: 0.0,
                ..Default::default()
            },
        ))
        .id();
    let second = world
        .spawn((
            LightOccluder2d::rect(Vec2::new(1.0, 2.0)),
            Transform::from_xy(0.8, 0.0),
            LightTransmittance2d {
                opacity: 0.0,
                ..Default::default()
            },
        ))
        .id();
    let mut probe = Probe::new(app, image);
    let open = HdrFrame::read(&mut probe).at(point);
    assert_pixel(open, [0.8, 0.8, 0.8, 1.0], TOLERANCE, "clear panes");

    probe.edit(|world| {
        world.entity_mut(first).insert(LightTransmittance2d {
            opacity: 0.75,
            tint: Color::rgb(0.2, 0.6, 1.0),
            reference_thickness: 0.5,
        });
    });
    let one = HdrFrame::read(&mut probe).at(point);
    assert_pixel(
        one,
        [open[0] * 0.4, open[1] * 0.7, open[2], 1.0],
        0.016,
        "one pane",
    );

    probe.edit(|world| {
        world.entity_mut(second).insert(LightTransmittance2d {
            opacity: 0.8,
            tint: Color::rgb(1.0, 0.5, 0.25),
            reference_thickness: 0.5,
        });
    });
    // The second pane is twice its reference thickness, so its throughput is squared.
    let two = HdrFrame::read(&mut probe).at(point);
    assert_pixel(
        two,
        [
            one[0],
            one[1] * 0.6_f32.powi(2),
            one[2] * 0.4_f32.powi(2),
            1.0,
        ],
        0.016,
        "two panes",
    );

    probe.edit(|world| {
        world.get_mut::<DirectionalLight2d>(sun).unwrap().elevation = std::f32::consts::FRAC_PI_4;
    });
    let angle = 2.0_f32.sqrt();
    assert_pixel(
        HdrFrame::read(&mut probe).at(point),
        [
            open[0] * 0.4_f32.powf(angle),
            open[1] * (0.7_f32 * 0.6_f32.powi(2)).powf(angle),
            open[2] * 0.4_f32.powf(2.0 * angle),
            1.0,
        ],
        0.016,
        "oblique ray uses physical chord length",
    );

    probe.edit(|world| {
        world.entity_mut(second).remove::<LightTransmittance2d>();
    });
    assert_pixel(
        HdrFrame::read(&mut probe).at(point),
        [0.0, 0.0, 0.0, 1.0],
        TOLERANCE,
        "stock opaque caster",
    );
    finish(probe);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn selective_soft_shadow_averages_five_aperture_rays_and_weights_mix() {
    let (mut app, image, _) = scene(Color::rgb(0.2, 0.2, 0.2));
    let world = app.world_mut().unwrap();
    rectangle(world, PIXEL_CENTER, Vec2::ONE, Color::WHITE);
    world.spawn((
        LightOccluder2d::rect(Vec2::new(0.12, 0.68)),
        LightOccluderOptions2d {
            occluder_mask: 2,
            ..Default::default()
        },
        Transform::from_translation((PIXEL_CENTER - Vec2::X * 2.0).extend(0.0)),
    ));
    let light = world
        .spawn((
            PointLight2d {
                radius: 8.0,
                intensity: 0.8,
                color: Color::rgb(1.0, 0.0, 0.0),
            },
            LightShadow2d::default(),
            LightInfluence2d {
                shadow_cull_mask: 2,
                blend_mode: LightBlendMode2d::Mix,
                ..Default::default()
            },
            Transform::from_translation((PIXEL_CENTER - Vec2::X * 4.0).extend(0.0)),
        ))
        .id();
    let mut probe = Probe::new(app, image);
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        [0.2, 0.2, 0.2, 1.0],
        TOLERANCE,
        "fully blocked hard-shadow mix has zero weight",
    );
    probe.edit(|world| world.get_mut::<LightShadow2d>(light).unwrap().source_radius = 1.0);
    // At the wall, the five equally weighted rays cross at Y offsets of ±0.5, ±0.25,
    // and 0. The center three are blocked, leaving 0.4 visibility times 0.25 falloff.
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        [0.26, 0.18, 0.18, 1.0],
        TOLERANCE,
        "five-ray penumbra weights Mix by RGB visibility",
    );
    finish(probe);
}
