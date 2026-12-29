use super::*;
use AsepriteLayerRole::*;
use flate2::{Compression, read::ZlibEncoder};
use std::io::Read;

fn word(out: &mut Vec<u8>, value: u16) {
    out.extend(value.to_le_bytes());
}
fn dword(out: &mut Vec<u8>, value: u32) {
    out.extend(value.to_le_bytes());
}
fn string(out: &mut Vec<u8>, value: &str) {
    word(out, value.len() as u16);
    out.extend(value.as_bytes());
}
fn chunk(kind: u16, data: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    dword(&mut out, data.len() as u32 + 6);
    word(&mut out, kind);
    out.extend(data);
    out
}
fn file(depth: u16, frames: Vec<Vec<Vec<u8>>>) -> Vec<u8> {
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
fn layer(name: &str, kind: u16, level: u16, blend: u16) -> Vec<u8> {
    let mut out = Vec::new();
    for n in [1, kind, level, 0, 0, blend] {
        word(&mut out, n);
    }
    out.extend([255, 0, 0, 0]);
    string(&mut out, name);
    chunk(0x2004, out)
}
fn cel(layer: u16, x: i16, opacity: u8, kind: u16, bytes: &[u8]) -> Vec<u8> {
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
fn text(value: &str) -> Vec<u8> {
    let mut data = 1u32.to_le_bytes().to_vec();
    string(&mut data, value);
    chunk(0x2020, data)
}
fn tags() -> Vec<u8> {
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
fn slice() -> Vec<u8> {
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
fn animation() -> Vec<u8> {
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
#[test]
fn native_linked_roles_events_tags_and_shared_trim() {
    let sprite = import_aseprite_binary(&animation()).unwrap();
    let first = &sprite.frames[0].images;
    assert_eq!(&first[&Normal][..4], &[128, 128, 255, 255]);
    assert_eq!(&first[&Emissive][..4], &[9, 0, 0, 255]);
    assert_eq!(&first[&Mask][..4], &[6, 5, 4, 255]);
    assert_eq!(first[&Albedo], [8, 9, 10, 255, 0, 0, 0, 0]);
    assert_eq!(
        sprite.frames[1].images[&Albedo],
        [0, 0, 0, 0, 8, 9, 10, 128]
    );
    assert_eq!(sprite.frames[1].images[&Normal], [0; 8]);
    assert_eq!(sprite.slices[0].pivot, Some([1, 0]));
    use AsepriteDataTarget::*;
    for (key, value) in [
        (Layer(0), "author"),
        (Tag(0), "first"),
        (Tag(1), "second"),
        (Slice(0), "anchor"),
        (Cel { frame: 0, layer: 2 }, "other"),
    ] {
        assert_eq!(sprite.user_data[&key].text.as_deref(), Some(value));
    }
    for (name, rev, ping) in [
        ("run", false, false),
        ("back", true, false),
        ("bounce", false, true),
        ("back-bounce", true, true),
    ] {
        let clip = sprite.animation.get(name).unwrap();
        assert_eq!(clip.mode() == PlaybackMode::PingPong, ping);
        assert_eq!(
            clip.frames()[0].event(),
            Some(if rev { "step" } else { "land" })
        );
        assert_eq!(
            clip.frames()[0].duration(),
            Duration::from_millis(if rev { 21 } else { 20 })
        );
        assert_eq!(clip.frames()[1].layout().unwrap().pivot, Some([1., 0.]));
    }
    let (atlas, packed) = sprite
        .pack_atlas(crate::sprite_atlas::SpriteAtlasPackConfig {
            trim_alpha: true,
            ..Default::default()
        })
        .unwrap();
    let entry = &atlas.albedo.entries["0"];
    let [x, y, w, h] = entry.pixel_rect;
    assert_eq!([w, h], [1, 1]);
    let i = 4 * (x + y * atlas.albedo.pages[0].width) as usize;
    assert_eq!(&atlas.normal[0].rgba[i..i + 4], &first[&Normal][..4]);
    assert_eq!(&atlas.orm[0].rgba[i..i + 4], &first[&Mask][..4]);
    assert_eq!(&atlas.emissive[0].rgba[i..i + 4], &first[&Emissive][..4]);
    let linked = &packed.get("back").unwrap().frames()[0];
    assert_eq!(linked.event(), Some("step"));
    assert_eq!(linked.layout().unwrap().sprite_source_offset, [1, 0]);
}
#[test]
fn indexed_replays_palette_on_link_and_grayscale_retains_alpha() {
    let mut palette = Vec::new();
    for n in [2, 1, 1, 0, 0] {
        dword(&mut palette, n);
    }
    palette.extend([0, 0, 7, 8, 9, 255]);
    let bytes = file(
        8,
        vec![
            vec![
                layer("base", 0, 0, 0),
                chunk(4, vec![1, 0, 0, 2, 255, 255, 255, 40, 50, 60]),
                cel(0, 0, 255, 0, &[1]),
            ],
            vec![cel(0, 0, 255, 1, &[0, 0]), chunk(0x2019, palette)],
            vec![cel(0, 1, 255, 2, &[0])],
        ],
    );
    let sprite = import_aseprite_binary(&bytes).unwrap();
    assert_eq!(&sprite.frames[0].images[&Albedo][..4], &[40, 50, 60, 255]);
    assert_eq!(&sprite.frames[1].images[&Albedo][..4], &[7, 8, 9, 255]);
    assert_eq!(sprite.frames[2].images[&Albedo], [0; 8]);
    let gray = file(
        16,
        vec![vec![layer("base", 0, 0, 0), cel(0, 0, 255, 2, &[77, 99])]],
    );
    assert_eq!(
        &import_aseprite_binary(&gray).unwrap().frames[0].images[&Albedo][..4],
        &[77, 77, 77, 99]
    );
}
#[test]
fn blend_visibility_and_linked_z_order() {
    for (blend, want) in [(1, 50), (2, 178), (4, 100), (5, 128), (16, 228)] {
        let mut hidden = layer("hidden", 0, 0, 0);
        hidden[6] = 0;
        let mut link = cel(0, 0, 255, 1, &[0, 0]);
        link[15] = 2;
        let data = file(
            32,
            vec![
                vec![
                    layer("base", 0, 0, 0),
                    layer("top", 0, 0, blend),
                    hidden,
                    cel(0, 0, 255, 0, &[100, 0, 0, 255]),
                    cel(1, 0, 255, 0, &[128, 0, 0, 255]),
                    cel(2, 0, 255, 0, &[0, 0, 0, 255]),
                ],
                vec![link, cel(1, 0, 255, 1, &[0, 0])],
            ],
        );
        let sprite = import_aseprite_binary(&data).unwrap();
        assert_eq!(sprite.frames[0].images[&Albedo][0], want);
        assert_eq!(sprite.frames[1].images[&Albedo][0], 100);
    }
}
#[test]
fn native_rejects_truncation_invalid_links_size_and_inflate_overrun() {
    let bytes = animation();
    for n in 0..bytes.len() {
        let mut bad = bytes[..n].to_vec();
        if n >= 4 {
            bad[..4].copy_from_slice(&(n as u32).to_le_bytes());
        }
        assert!(import_aseprite_binary(&bad).is_err());
    }
    for i in 0..bytes.len() {
        let mut mutated = bytes.clone();
        mutated[i] ^= 255;
        let _ = import_aseprite_binary(&mutated);
    }
    for offset in [4, 8, 128, 132, 144] {
        let mut bad = bytes.clone();
        bad[offset..offset + 4].fill(255);
        assert!(import_aseprite_binary(&bad).is_err());
    }
    for bad in [
        cel(0, 0, 255, 1, &[0, 0]),
        cel(0, 0, 255, 2, &[42; 8192]),
        cel(0, 0, 255, 0, &[42; 3]),
        chunk(0x2022, vec![255; 8]),
        chunk(0x2019, vec![255; 16]),
    ] {
        assert!(import_aseprite_binary(&file(32, vec![vec![layer("a", 0, 0, 0), bad]])).is_err());
    }
}

#[test]
fn isolated_group_applies_opacity_once_and_rejects_bad_hierarchy() {
    let mut group = layer("fx_mask", 1, 0, 0);
    group[18] = 128;
    let bytes = file(
        32,
        vec![vec![
            group,
            layer("a", 0, 1, 0),
            layer("b", 0, 1, 0),
            cel(1, 0, 255, 0, &[2, 3, 4, 255]),
            cel(2, 0, 255, 0, &[5, 6, 7, 255]),
        ]],
    );
    let sprite = import_aseprite_binary(&bytes).unwrap();
    assert_eq!(&sprite.frames[0].images[&Mask][..4], &[5, 6, 7, 128]);
    for invalid in [layer("orphan", 0, 1, 0), layer("bad blend", 0, 0, 99)] {
        assert!(import_aseprite_binary(&file(32, vec![vec![invalid]])).is_err());
    }
}

#[test]
fn cumulative_link_work_and_truncated_zlib_are_rejected() {
    let mut compressed = cel(0, 0, 255, 2, &[4, 5, 6, 255]);
    compressed.pop();
    let len = compressed.len() as u32;
    compressed[..4].copy_from_slice(&len.to_le_bytes());
    assert!(
        import_aseprite_binary(&file(32, vec![vec![layer("base", 0, 0, 0), compressed]])).is_err()
    );
    let mut image = cel(0, 0, 255, 2, &vec![0; 1024 * 1024]);
    image[22..26].copy_from_slice(&[0, 4, 0, 4]);
    let mut frames = vec![vec![layer("base", 0, 0, 0), image]];
    frames.extend((0..31).map(|_| vec![cel(0, 0, 255, 1, &[0, 0])]));
    let err = import_aseprite_binary(&file(8, frames)).unwrap_err();
    assert!(err.to_string().contains("budget"));
}
