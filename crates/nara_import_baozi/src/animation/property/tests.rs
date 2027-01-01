use super::*;
use baozi::Scene;
use baozi::scene::{AnimationMarker, MetadataValue, Node};
use nara_core::Affine3A;

#[test]
fn zero_animation_rotation_returns_an_import_error() {
    let error = normalize_rotation([0.0; 4]).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("animation keyframe rotation must be non-zero")
    );
    assert_eq!(
        normalize_rotation([0.0, 0.0, 0.0, 2.0]).unwrap(),
        Quat::IDENTITY
    );
}

#[test]
fn animation_rotation_normalization_handles_extreme_finite_magnitudes() {
    for magnitude in [f32::from_bits(1), f32::MAX] {
        assert_eq!(
            normalize_rotation([magnitude; 4]).unwrap(),
            Quat::from_xyzw(0.5, 0.5, 0.5, 0.5),
        );
    }
}

#[test]
fn cubic_rotation_targets_unified_transform_and_keeps_raw_derivatives() {
    let id = "10000000-0000-0000-0000-000000000001".parse().unwrap();
    let node = ModelNode {
        id,
        name: String::new(),
        parent: None,
        local_transform: nara_core::Affine3A::IDENTITY,
        primitives: Vec::new(),
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    };
    let incoming = [-2.0, 4.0, 0.0, 1.0];
    let outgoing = [3.0, 0.0, -5.0, 2.0];
    let channel = AnimationChannel::new(
        AnimationTarget::NodeRotation(NodeId::new(0)),
        AnimationInterpolation::CubicSpline,
        vec![0.0],
        AnimationValues::Quat(vec![incoming, [0.0, 0.0, 0.0, -1.0], outgoing]),
    );
    let clip = encode_clip(&AnimationClip::new(1.0, vec![channel]), &[node], &[0], &[]).unwrap();
    let [track] = clip.tracks() else {
        panic!("expected one rotation track")
    };
    assert_eq!(track.target_child, Some(id));
    assert_eq!(track.component.as_str(), "nara.Transform");
    assert_eq!(track.path, ComponentFieldPath::from_fields(["rotation"]));
    let key = &track.keyframes()[0];
    assert_eq!(key.value, KeyframeValue::Quat(-Quat::IDENTITY));
    let tangents = key.tangents.as_ref().unwrap();
    assert_eq!(
        tangents.incoming,
        KeyframeValue::Vec4(Vec4::from_array(incoming))
    );
    assert_eq!(
        tangents.outgoing,
        KeyframeValue::Vec4(Vec4::from_array(outgoing))
    );
}

fn test_node() -> ModelNode {
    ModelNode {
        id: "10000000-0000-0000-0000-000000000001".parse().unwrap(),
        name: "Root".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        primitives: Vec::new(),
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    }
}

#[test]
fn animation_markers_map_and_deduplicate_by_quantized_duration_and_name() {
    let node = test_node();
    let channel = AnimationChannel::new(
        AnimationTarget::NodeTranslation(NodeId::new(0)),
        AnimationInterpolation::Linear,
        vec![0.0, 1.0],
        AnimationValues::Vec3(vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]]),
    );
    let mut range_marker = AnimationMarker::new("Footstep", 0.5);
    range_marker.duration = Some(0.15);
    range_marker
        .metadata
        .insert("foot".into(), MetadataValue::String("left".into()));
    let mut sub_ns_collision = AnimationMarker::new("Footstep", 0.5 + 0.2e-9);
    sub_ns_collision
        .metadata
        .insert("foot".into(), MetadataValue::String("duplicate".into()));

    let mut raw_clip = AnimationClip::new(1.0, vec![channel]);
    raw_clip.markers = vec![
        AnimationMarker::new("Hit", 0.75),
        range_marker,
        AnimationMarker::new("StepB", 0.25),
        AnimationMarker::new("Footstep", 0.5),
        AnimationMarker::new("StepA", 0.25),
        sub_ns_collision,
    ];

    let encoded = encode_clip(&raw_clip, &[node], &[0], &[]).unwrap();
    let cooked = encoded.encode_cooked().unwrap();
    let decoded = PropertyAnimationClip::from_cooked(&cooked).unwrap();
    assert_eq!(
        decoded.markers(),
        [
            PropertyMarker {
                time: Duration::from_millis(250),
                name: "StepA".into(),
            },
            PropertyMarker {
                time: Duration::from_millis(250),
                name: "StepB".into(),
            },
            PropertyMarker {
                time: Duration::from_millis(500),
                name: "Footstep".into(),
            },
            PropertyMarker {
                time: Duration::from_millis(750),
                name: "Hit".into(),
            },
        ]
    );
}

#[test]
fn encode_clip_rejects_residual_euler_bezier_and_sub_nanosecond_collisions() {
    let node = test_node();

    // 1. Residual unbaked NodeEulerRotation must return an explicit error.
    let euler_channel = AnimationChannel::new(
        AnimationTarget::NodeEulerRotation {
            node: NodeId::new(0),
            order: EulerOrder::Xyz,
        },
        AnimationInterpolation::Linear,
        vec![0.0, 1.0],
        AnimationValues::Vec3(vec![
            [0.0, 0.0, 0.0],
            [0.0, std::f32::consts::FRAC_PI_2, 0.0],
        ]),
    );
    let euler_err = encode_clip(
        &AnimationClip::new(1.0, vec![euler_channel]),
        std::slice::from_ref(&node),
        &[0],
        &[],
    )
    .unwrap_err()
    .to_string();
    assert!(
        euler_err.contains("unbaked Euler rotation"),
        "expected explicit Euler error, got: {euler_err}"
    );

    // 2. Residual unlowered Bezier interpolation must return an explicit error.
    let bezier_channel = AnimationChannel::new(
        AnimationTarget::NodeTranslation(NodeId::new(0)),
        AnimationInterpolation::Bezier,
        vec![0.0, 1.0],
        AnimationValues::Vec3(vec![
            [0.0, 0.0, 0.0],
            [0.0, 0.0, 0.0],
            [0.25, 0.0, 0.0],
            [0.75, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
        ]),
    );
    let bezier_err = encode_clip(
        &AnimationClip::new(1.0, vec![bezier_channel]),
        std::slice::from_ref(&node),
        &[0],
        &[],
    )
    .unwrap_err()
    .to_string();
    assert!(
        bezier_err.contains("unlowered Bezier"),
        "expected explicit Bezier error, got: {bezier_err}"
    );

    // 3. Final Duration quantization still rejects sub-nanosecond collisions directly.
    let colliding = AnimationChannel::new(
        AnimationTarget::NodeTranslation(NodeId::new(0)),
        AnimationInterpolation::Linear,
        vec![0.0, 0.25e-9],
        AnimationValues::Vec3(vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]]),
    );
    let collision_err = encode_clip(
        &AnimationClip::new(1.0, vec![colliding]),
        &[node],
        &[0],
        &[],
    )
    .unwrap_err()
    .to_string();
    assert!(
        collision_err.contains("translation keyframe 1 rounds to the same nanosecond"),
        "expected nanosecond collision error, got: {collision_err}"
    );
}

#[test]
fn geometry_prepare_bakes_euler_and_lowers_bezier_and_surfaces_unbaked_linear_euler() {
    let mut scene = Scene::default();
    let mut root_node = Node::default();
    root_node.name = Some("Root".into());
    scene.nodes.push(root_node);
    let root = NodeId::new(0);
    scene.roots.push(root);
    let euler = AnimationChannel::new(
        AnimationTarget::NodeEulerRotation {
            node: root,
            order: EulerOrder::Xyz,
        },
        AnimationInterpolation::Linear,
        vec![0.0, 1.0],
        AnimationValues::Vec3(vec![
            [0.0, 0.0, 0.0],
            [0.0, std::f32::consts::FRAC_PI_2, 0.0],
        ]),
    );
    let bezier = AnimationChannel::new(
        AnimationTarget::NodeTranslation(root),
        AnimationInterpolation::Bezier,
        vec![0.0, 1.0],
        AnimationValues::Vec3(vec![
            [0.0, 0.0, 0.0],
            [0.0, 0.0, 0.0],
            [0.33, 0.0, 0.0],
            [0.66, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
        ]),
    );
    let mut clip = AnimationClip::new(1.0, vec![euler, bezier]);
    clip.markers.push(AnimationMarker::new("Apex", 0.5));
    scene.animations.push(clip);

    let mut warnings = Vec::new();
    let prepared = crate::geometry::prepare(scene, "fbx", &mut warnings).unwrap();
    let conditioned = &prepared.scene.animations[0];
    assert!(
        conditioned
            .channels
            .iter()
            .all(|ch| !matches!(ch.target, AnimationTarget::NodeEulerRotation { .. })),
        "Euler channel should be baked into NodeRotation"
    );
    assert!(
        conditioned
            .channels
            .iter()
            .all(|ch| ch.interpolation != AnimationInterpolation::Bezier),
        "Bezier channel should be lowered to CubicSpline"
    );
    let encoded = encode_clip(conditioned, &[test_node()], &[0], &[]).unwrap();
    assert_eq!(encoded.tracks().len(), 2);
    assert_eq!(encoded.markers().len(), 1);
    assert_eq!(encoded.markers()[0].name, "Apex");

    // Multi-axis Linear-extrapolated Euler channel outside keyed range stays unbaked by
    // BakeEulerRotations::default() with a postprocess warning, and encode_clip rejects it.
    let mut unbaked_scene = Scene::default();
    let mut unbaked_node = Node::default();
    unbaked_node.name = Some("Root".into());
    unbaked_scene.nodes.push(unbaked_node);
    let unbaked_root = NodeId::new(0);
    unbaked_scene.roots.push(unbaked_root);
    let mut linear_extrap_euler = AnimationChannel::new(
        AnimationTarget::NodeEulerRotation {
            node: unbaked_root,
            order: EulerOrder::Xyz,
        },
        AnimationInterpolation::Linear,
        vec![0.25, 0.75],
        AnimationValues::Vec3(vec![[0.0, 0.0, 0.0], [0.5, 0.5, 0.0]]),
    );
    linear_extrap_euler.extrapolation = AnimationExtrapolation::Linear;
    unbaked_scene
        .animations
        .push(AnimationClip::new(1.0, vec![linear_extrap_euler]));
    let mut unbaked_warnings = Vec::new();
    let prepared_unbaked =
        crate::geometry::prepare(unbaked_scene, "fbx", &mut unbaked_warnings).unwrap();
    assert!(
        unbaked_warnings.iter().any(|w| matches!(
            w,
            crate::ModelImportWarning::PostProcess { pass, .. } if *pass == "bake_euler_rotations"
        )),
        "expected BakeEulerRotations warning, got: {unbaked_warnings:?}"
    );
    let err = encode_clip(
        &prepared_unbaked.scene.animations[0],
        &[test_node()],
        &[0],
        &[],
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("unbaked Euler rotation"), "{err}");
}
