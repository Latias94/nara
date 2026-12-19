use nara::{prelude::*, render3d::geometry};

pub fn toggle_shadows(filter: &mut ShadowFilterMode) {
    *filter = match *filter {
        ShadowFilterMode::Pcf => ShadowFilterMode::Pcss {
            light_angular_radius: 0.035,
            pcss_penumbra_scale: 1.5,
        },
        ShadowFilterMode::Pcss { .. } => ShadowFilterMode::Pcf,
    };
}

pub fn toggle_glass(
    commands: &mut Commands,
    deployed: &mut bool,
    mode: &mut TransparencyMode,
    center: Vec3,
    size: Vec2,
) -> SystemResult {
    if !*deployed {
        let pane = geometry::quad(size)?;
        for (angle, tint) in [
            (-0.48, Color::rgba(0.04, 0.78, 1.0, 0.46)),
            (0.48, Color::rgba(1.0, 0.32, 0.06, 0.46)),
        ] {
            commands.spawn((
                Name::new("Transparency comparison"),
                NotShadowCaster,
                Mesh3d::from_mesh(pane.clone()),
                StandardMaterial::unlit(tint)
                    .alpha_mode(AlphaMode::Blend(nara::asset::BlendMode::Straight))
                    .double_sided(true),
                Transform3d::from_translation(center).with_rotation(Quat::from_rotation_y(angle)),
            ));
        }
        *deployed = true;
    }
    *mode = match *mode {
        TransparencyMode::Sorted => TransparencyMode::WeightedBlendedOit,
        TransparencyMode::WeightedBlendedOit => TransparencyMode::Sorted,
    };
    Ok(())
}
