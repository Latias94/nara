/// Append the companion payload and the little-endian native length trailer.
pub fn frame(mut native: Vec<u8>, extra: &[u8], limit: usize) -> Option<Vec<u8>> {
    let len = u32::try_from(native.len()).ok()?;
    if native.len().checked_add(extra.len())?.checked_add(4)? > limit {
        return None;
    }
    native.extend_from_slice(extra);
    native.extend(len.to_le_bytes());
    Some(native)
}

pub fn split_frame(data: &[u8], limit: usize) -> Option<(&[u8], &[u8])> {
    if data.len() > limit {
        return None;
    }
    let (payload, trailer) = data.split_at_checked(data.len().checked_sub(4)?)?;
    let len = usize::try_from(u32::from_le_bytes(trailer.try_into().ok()?)).ok()?;
    payload.split_at_checked(len)
}

#[test]
fn frame_is_bounded_and_has_a_fixed_width_trailer() {
    let bytes = frame(vec![1, 2], &[3], 7).unwrap();
    assert_eq!(bytes, [1, 2, 3, 2, 0, 0, 0]);
    assert_eq!(split_frame(&bytes, 7), Some((&bytes[..2], &bytes[2..3])));
    assert!(frame(vec![1, 2], &[3], 6).is_none());
    assert!(split_frame(&bytes, 6).is_none());
    assert!(split_frame(&[0; 3], 7).is_none());
    assert!(split_frame(&[255; 4], 7).is_none());
}
