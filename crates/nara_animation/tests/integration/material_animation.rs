use nara_animation::{
    material_base_color_path, material_emissive_path, material_metallic_path,
    material_parameter_path, material_roughness_path,
};

#[test]
fn shader_parameter_id_stays_one_segment() {
    let path = material_parameter_path("surface.damage_flash");
    assert_eq!(path.segments().len(), 2);
    assert_eq!(
        material_base_color_path().top_level_field(),
        Some("base_color")
    );
    assert_eq!(material_emissive_path().top_level_field(), Some("emissive"));
    assert_eq!(material_metallic_path().top_level_field(), Some("metallic"));
    assert_eq!(
        material_roughness_path().top_level_field(),
        Some("roughness")
    );
}

#[cfg(feature = "runtime")]
#[test]
fn material_tween_rejects_nonfinite_endpoints_before_sampling() {
    use nara_animation::{Easing, PropertyAnimationError, Tween2d, Tween3d};
    use std::time::Duration;
    for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let tween =
            Tween3d::new(Duration::ZERO, Easing::Linear).with_material_roughness(0.2, invalid);
        assert_eq!(
            tween.error(),
            Some(&PropertyAnimationError::WrongValue(
                material_roughness_path()
            ))
        );
        let tween = Tween2d::new(Duration::ZERO, Easing::Linear)
            .with_material_parameter("flash", invalid, 0.0_f32);
        assert_eq!(
            tween.error(),
            Some(&PropertyAnimationError::WrongValue(
                material_parameter_path("flash")
            ))
        );
    }
}

#[test]
fn material_aliases_are_canonical_before_duplicate_detection() {
    use nara_animation::{
        Easing, KeyframeValue, MATERIAL_ANIMATION_COMPONENT_ID, PropertyAnimationClip,
        PropertyAnimationClipError, PropertyKeyframe, PropertyPlaybackMode, PropertyTrack,
    };
    use nara_reflect::ComponentTypeId;
    use std::time::Duration;
    let track = |path| {
        PropertyTrack::new(
            None,
            ComponentTypeId::new(MATERIAL_ANIMATION_COMPONENT_ID),
            path,
            vec![PropertyKeyframe::new(
                Duration::ZERO,
                KeyframeValue::F32(0.0),
                Easing::Step,
            )],
        )
        .unwrap()
    };
    for (alias, path) in [
        ("tint", material_base_color_path()),
        (
            "shader.surface.flash",
            material_parameter_path("surface.flash"),
        ),
    ] {
        let mut a = track(alias.parse().unwrap());
        assert_eq!(a.path, path);
        a.path = alias.parse().unwrap();
        let clip = PropertyAnimationClip::new(
            Duration::from_secs(1),
            PropertyPlaybackMode::Loop,
            vec![a, track(path)],
            vec![],
        );
        assert!(matches!(
            clip,
            Err(PropertyAnimationClipError::DuplicateTrack)
        ));
    }
}

#[cfg(feature = "cooked")]
#[test]
fn material_cooked_tracks_keep_wire_order_validation_before_alias_normalization() {
    use nara_animation::{
        Easing, KeyframeValue, MATERIAL_ANIMATION_COMPONENT_ID, PropertyAnimationClip,
        PropertyKeyframe, PropertyPlaybackMode, PropertyTrack,
    };
    use nara_reflect::ComponentTypeId;
    use std::time::Duration;
    let tracks = ["shader.gain", "tone"].map(|name| {
        PropertyTrack::new(
            None,
            ComponentTypeId::new(MATERIAL_ANIMATION_COMPONENT_ID),
            name.parse().unwrap(),
            vec![PropertyKeyframe::new(
                Duration::ZERO,
                KeyframeValue::F32(0.5),
                Easing::Step,
            )],
        )
        .unwrap()
    });
    let clip = PropertyAnimationClip::new(
        Duration::from_secs(1),
        PropertyPlaybackMode::Loop,
        tracks.into(),
        vec![],
    )
    .unwrap();
    // Reproduce a previously cooked tint track following a shader track on the wire.
    let mut bytes = clip.encode_cooked().unwrap();
    let start = bytes
        .windows(4)
        .position(|window| window == b"tone")
        .unwrap();
    bytes[start..start + 4].copy_from_slice(b"tint");
    let decoded = PropertyAnimationClip::from_cooked(&bytes).unwrap();
    assert_eq!(decoded.tracks()[0].path, material_base_color_path());
    assert_eq!(decoded.tracks()[1].path, material_parameter_path("gain"));
}
