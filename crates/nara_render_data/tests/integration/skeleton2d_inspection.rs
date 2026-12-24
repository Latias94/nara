use nara_core::{Affine2, Vec2};
use nara_render_data::{Bone2d, Skeleton2d, SkinWeight2d};

fn arm() -> Skeleton2d {
    Skeleton2d {
        joints: vec![Default::default(); 2],
    }
}

#[test]
fn checks_unpacked_influences_and_malformed_joint_graphs() {
    let bones = [Bone2d::default(), Bone2d::new(Affine2::from_scale(Vec2::X))];
    let report = arm().inspect_influences(
        &bones,
        &[Some(1), Some(0)],
        [
            vec![(0, 0.0)],
            vec![(2, 1.0)],
            vec![(1, 0.2); 5],
            vec![(1, 0.99)],
            vec![(1, -1.0), (0, 2.0)],
            vec![(0, f32::NAN)],
            vec![(0, 1.00001), (u16::MAX, 0.0)],
        ],
    );
    assert!(!report.is_valid());
    assert_eq!(report.invalid_bind_poses, [1]);
    assert_eq!(report.unordered_parents, [0]);
    assert_eq!(report.parent_cycles, [0]);
    assert_eq!(report.max_influences, 5);
    let issues = &report.weight_issues;
    assert_eq!(issues.len(), 6);
    assert!(issues[0].zero_weight);
    assert_eq!(issues[1].out_of_range_bone, Some(2));
    assert!(issues[2].too_many_influences);
    assert!(issues[3].unnormalized);
    assert!(issues[4].invalid_weight && issues[5].invalid_weight);
    assert!(
        arm()
            .rebind_rest_pose(Affine2::IDENTITY, &[Affine2::from_scale(Vec2::Y); 2])
            .is_err()
    );
}

#[cfg(feature = "authoring")]
fn reopen<T: serde::Serialize + serde::de::DeserializeOwned>(value: T) -> T {
    ron::from_str(&ron::to_string(&value).unwrap()).unwrap()
}

#[test]
fn rebound_elbow_preserves_bending_bounds_normal_and_socket() {
    let rig = arm();
    #[cfg(all(feature = "authoring", feature = "serde"))]
    let rig = reopen(rig);
    let origin = Affine2::from_translation(Vec2::new(17.0, 5.0));
    let elbow = Affine2::from_translation(Vec2::X * 2.0);
    let bones = rig
        .rebind_rest_pose(origin, &[origin, origin * elbow])
        .unwrap();
    let mut socket = Skeleton2d::socket("hand", 1);
    socket.local_offset = Vec2::X;
    socket.local_rotation = std::f32::consts::FRAC_PI_2;
    let weights = [
        SkinWeight2d::rigid(0),
        SkinWeight2d::rigid(1),
        SkinWeight2d::rigid(1),
    ];
    #[cfg(feature = "authoring")]
    let (bones, weights, socket) = reopen((bones, weights, socket));
    assert!(
        rig.inspect_bind_pose_and_weights(&bones, &[None, Some(0)], &weights)
            .is_valid()
    );
    assert_eq!(bones[1].inverse_bind(), elbow.inverse());
    let bend = elbow * Affine2::from_cols(Vec2::Y, -Vec2::X, Vec2::ZERO);
    for sign in [1.0, -1.0] {
        let root = Affine2::from_scale(Vec2::new(sign, 1.0));
        let posed = [root, root * bend];
        let skin = posed[1] * bones[1].inverse_bind();
        let normal = skin.matrix2.inverse().transpose() * Vec2::Y;
        assert_eq!(normal, -Vec2::X * sign);
        let positions = [Vec2::ZERO, Vec2::new(3.0, 0.0), Vec2::new(3.0, 1.0)];
        let mut bounds = (Vec2::ZERO, Vec2::ZERO);
        for (point, weight) in positions.into_iter().zip(weights) {
            let joint = usize::from(weight.joints[0]);
            let p = (posed[joint] * bones[joint].inverse_bind()).transform_point2(point);
            bounds = (bounds.0.min(p), bounds.1.max(p));
        }
        let tip = Vec2::new(sign * 2.0, 1.0);
        assert_eq!(bounds, (tip.min(Vec2::ZERO), tip.max(Vec2::ZERO)));
        let world = socket.evaluate_socket_world_transform(&posed).unwrap();
        assert_eq!(world.translation, tip);
        assert!(world.matrix2.x_axis.abs_diff_eq(normal, 1e-6));
        assert_eq!(world.matrix2.determinant().signum(), sign);
    }
    let mut rigid = socket;
    rigid.inherit_scale = false;
    rigid.inherit_flip = false;
    let scaled = Affine2::from_scale(Vec2::new(-2.0, 3.0));
    let world = rigid.evaluate_socket_world_transform(&[scaled; 2]).unwrap();
    assert_eq!(world.translation, Vec2::X);
    assert!(world.matrix2.x_axis.abs_diff_eq(Vec2::Y, 1e-6));
}
