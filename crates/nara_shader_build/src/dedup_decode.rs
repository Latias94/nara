fn read_varint(bytes: &[u8], cursor: &mut usize) -> usize {
    let mut value = 0u32;
    let mut shift = 0u32;
    loop {
        let byte = bytes[*cursor];
        *cursor += 1;
        value |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return value as usize;
        }
        shift += 7;
    }
}

pub fn decode_shader(pool: &str, ops: &[u8], start: usize, end: usize) -> String {
    let mut cursor = start;
    let mut out = if cursor < end {
        String::with_capacity(read_varint(ops, &mut cursor))
    } else {
        String::new()
    };
    while cursor < end {
        let offset = read_varint(ops, &mut cursor);
        let len = read_varint(ops, &mut cursor);
        out.push_str(&pool[offset..offset + len]);
    }
    out
}
