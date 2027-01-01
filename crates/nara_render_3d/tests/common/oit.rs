fn layer(world: &mut World, red: bool) {
    let (color, position, blend) = if red {
        (
            Color::rgba(1.0, 0.0, 0.0, 0.5),
            Vec3::new(-0.25, 0.0, -2.0),
            BlendMode::Straight,
        )
    } else {
        (
            Color::rgba(0.0, 0.0, 1.0, 0.5),
            Vec3::new(0.25, 0.0, -4.0),
            BlendMode::Premultiplied,
        )
    };
    spawn_quad(
        world,
        Vec2::splat(0.625),
        position,
        unlit(color, AlphaMode::Blend(blend)),
    );
}

fn glass(world: &mut World) {
    let material = Material3dAsset::new(Material3dDescriptor {
        transmission_factor: 1.0,
        ..Default::default()
    })
    .unwrap();
    spawn_quad(
        world,
        Vec2::splat(0.2),
        Vec3::NEG_Z,
        StandardMaterial::from_asset(Arc::new(material)),
    );
}

fn frame(world: &mut World, samples: MsaaSamples) -> RenderFramePacket {
    let image = image_target(32, 32);
    let camera = world
        .spawn((
            Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        msaa: samples,
                        ..Default::default()
                    },
                ),
                ..Camera::pbr_3d()
            },
            HdrSettings::linear(),
        ))
        .id();
    propagate_scene(world);
    let mut view = full_view(image, camera, Mat4::IDENTITY);
    view.load = ViewLoadOp::Clear(Color::rgb(0.0, 1.0, 0.0));
    single_target(image, [view])
}
