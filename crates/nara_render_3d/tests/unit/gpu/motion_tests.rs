use super::*;
#[test]
fn static_previous_poses_write_zero_bytes_and_one_move_writes_one_pose() {
    let resident =
        vec![DrawData::from_transform(nara_core::Affine3A::IDENTITY, Vec3::ZERO).unwrap(); 4700];
    let mut next = resident.clone();
    let upload = |data: &[DrawData]| {
        let dirty = pose_changes(&resident, data);
        (dirty.start, std::mem::size_of_val(&data[dirty]))
    };
    assert_eq!(upload(&next).1, 0);
    assert_eq!(upload(&next[..4000]).1, 0);
    next[1500] =
        DrawData::from_transform(nara_core::Affine3A::from_translation(Vec3::X), Vec3::ZERO)
            .unwrap();
    assert_eq!(upload(&next), (1500, 256));
    assert_eq!(pose_changes(&next, &next).len(), 0);
    next[42].skin_offset = INVALID_POSE;
    assert_eq!(pose_changes(&resident, &next), 42..1501);
    assert_eq!(pose_changes(&[], &next), 0..4700);
}
