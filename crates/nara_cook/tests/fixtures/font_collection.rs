const CJK: &[u8] = include_bytes!("NotoSansSC-Callsign.otf");

// Two independent directory entries can share the same SFNT data.
fn collection() -> Vec<u8> {
    let mut bytes = b"ttcf\0\x01\0\0\0\0\0\x02\0\0\0\x14\0\0\0\x14".to_vec();
    bytes.extend_from_slice(CJK);
    let count = u16::from_be_bytes([CJK[4], CJK[5]]);
    for record in bytes[32..]
        .as_chunks_mut::<16>()
        .0
        .iter_mut()
        .take(count as usize)
    {
        let offset = u32::from_be_bytes(record[8..12].try_into().unwrap());
        record[8..12].copy_from_slice(&(offset + 20).to_be_bytes());
    }
    bytes
}
