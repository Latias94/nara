use flate2::{Compression, read::ZlibEncoder};
use std::io::Read;

pub(super) fn word(out: &mut Vec<u8>, value: u16) {
    out.extend(value.to_le_bytes());
}
pub(super) fn dword(out: &mut Vec<u8>, value: u32) {
    out.extend(value.to_le_bytes());
}
pub(super) fn string(out: &mut Vec<u8>, value: &str) {
    word(out, value.len() as u16);
    out.extend(value.as_bytes());
}
pub(super) fn chunk(kind: u16, data: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    dword(&mut out, data.len() as u32 + 6);
    word(&mut out, kind);
    out.extend(data);
    out
}
pub(super) fn file(depth: u16, frames: Vec<Vec<Vec<u8>>>) -> Vec<u8> {
    let mut out = vec![0; 4];
    for v in [0xa5e0, frames.len() as u16, 2, 1, depth] {
        word(&mut out, v);
    }
    dword(&mut out, 3);
    out.resize(128, 0);
    for (i, chunks) in frames.into_iter().enumerate() {
        let len = chunks.iter().map(Vec::len).sum::<usize>();
        dword(&mut out, len as u32 + 16);
        word(&mut out, 0xf1fa);
        word(&mut out, chunks.len() as u16);
        word(&mut out, 20 + i as u16);
        word(&mut out, 0);
        dword(&mut out, chunks.len() as u32);
        out.extend(chunks.into_iter().flatten());
    }
    let size = out.len() as u32;
    out[..4].copy_from_slice(&size.to_le_bytes());
    out
}
pub(super) fn layer(name: &str, kind: u16, level: u16, blend: u16) -> Vec<u8> {
    let mut out = Vec::new();
    for n in [1, kind, level, 0, 0, blend] {
        word(&mut out, n);
    }
    out.extend([255, 0, 0, 0]);
    string(&mut out, name);
    chunk(0x2004, out)
}
pub(super) fn cel(layer: u16, x: i16, opacity: u8, kind: u16, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    word(&mut out, layer);
    word(&mut out, x as u16);
    word(&mut out, 0);
    out.push(opacity);
    word(&mut out, kind);
    out.extend([0; 7]);
    if kind != 1 {
        word(&mut out, 1);
        word(&mut out, 1);
    }
    if kind == 2 {
        ZlibEncoder::new(bytes, Compression::default())
            .read_to_end(&mut out)
            .unwrap();
    } else {
        out.extend(bytes);
    }
    chunk(0x2005, out)
}
pub(super) fn text(value: &str) -> Vec<u8> {
    let mut data = 1u32.to_le_bytes().to_vec();
    string(&mut data, value);
    chunk(0x2020, data)
}
pub(super) fn tags() -> Vec<u8> {
    let mut out = vec![4];
    out.resize(10, 0);
    for (i, name) in ["run", "back", "bounce", "back-bounce"].iter().enumerate() {
        word(&mut out, 0);
        word(&mut out, 1);
        out.push(i as u8);
        out.extend([0; 12]);
        string(&mut out, name);
    }
    chunk(0x2018, out)
}
pub(super) fn slice() -> Vec<u8> {
    let mut out = Vec::new();
    for v in [1, 2, 0] {
        dword(&mut out, v);
    }
    string(&mut out, "pivot");
    for v in [0, 0, 0, 2, 1, 1, 0] {
        dword(&mut out, v);
    }
    chunk(0x2022, out)
}
pub(super) fn animation() -> Vec<u8> {
    file(
        32,
        vec![
            vec![
                layer("paint", 0, 0, 0),
                text("author"),
                layer("fx_Normal", 1, 0, 0),
                layer("bumps", 0, 1, 0),
                layer("fire_EMISSIVE", 0, 0, 0),
                layer("armor_mask", 0, 0, 0),
                cel(2, 0, 255, 0, &[128, 128, 255, 255]),
                text("other"),
                cel(0, 0, 255, 2, &[8, 9, 10, 255]),
                text("land"),
                cel(3, 0, 255, 0, &[9, 0, 0, 255]),
                cel(4, 0, 255, 0, &[6, 5, 4, 255]),
                tags(),
                text("first"),
                text("second"),
                slice(),
                text("anchor"),
            ],
            vec![cel(0, 1, 128, 1, &[0, 0]), text("step")],
        ],
    )
}
