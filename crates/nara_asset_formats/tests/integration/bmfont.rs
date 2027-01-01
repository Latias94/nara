use nara_asset_formats::bmfont::{
    BitmapFontMetrics, BmFontChannel as Ch, BmFontError, parse_bmfont,
};

const TEXT: &str = r#"info face="Test \"A\" & B" size=-16 bold=0 italic=0 charset="" unicode=1 padding=0,0,0,0
common lineHeight=20 base=15 scaleW=64 scaleH=32 pages=1 packed=1 alphaChnl=0 redChnl=1 greenChnl=2 blueChnl=4
page id=0 file="sprite 0.png"
chars count=1
char id=65 x=8 y=4 width=16 height=8 xoffset=-2 yoffset=3 xadvance=14 page=0 chnl=8
kernings count=1
kerning first=65 second=65 amount=-2
"#;

const XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<font><!-- descriptor -->
<info face="Test &quot;A&quot; &amp; &#x42;" size="16"/>
<common lineHeight="20" base="15" scaleW="64" scaleH="32" pages="1" packed="1" alphaChnl="0" redChnl="1" greenChnl="2" blueChnl="4"/>
<pages><page id='0' file='sprite &#48;.png'></page></pages>
<chars count="1"><char id="65" x="8" y="4" width="16" height="8" xoffset="-2" yoffset="3" xadvance="14" page="0" chnl="8"/></chars>
<kernings count="1"><kerning first="65" second="65" amount="-2"/></kernings>
</font>"#;

fn block(data: &mut Vec<u8>, id: u8, bytes: &[u8]) {
    data.push(id);
    data.extend((bytes.len() as u32).to_le_bytes());
    data.extend(bytes);
}

fn binary() -> Vec<u8> {
    binary_with_missing(0)
}

fn binary_with_missing(count: usize) -> Vec<u8> {
    let mut data = b"BMF\x03".to_vec();
    let mut info = vec![0; 14];
    info[..2].copy_from_slice(&(-16i16).to_le_bytes());
    info[2] = 0x04; // Unicode
    info.extend(b"Test \"A\" & B\0");
    block(&mut data, 1, &info);
    block(
        &mut data,
        2,
        &[20, 0, 15, 0, 64, 0, 32, 0, 1, 0, 128, 0, 1, 2, 4],
    );
    block(&mut data, 3, b"sprite 0.png\0");
    let mut glyph = [
        65, 0, 0, 0, 8, 0, 4, 0, 16, 0, 8, 0, 254, 255, 3, 0, 14, 0, 0, 8,
    ];
    let mut glyphs = glyph.to_vec();
    glyph[..4].fill(0xff);
    for _ in 0..count {
        glyphs.extend(glyph);
    }
    block(&mut data, 4, &glyphs);
    block(&mut data, 5, &[65, 0, 0, 0, 65, 0, 0, 0, 254, 255]);
    data
}

#[test]
fn all_encodings_produce_identical_metrics_and_coordinates() {
    let metrics = BitmapFontMetrics::parse(TEXT.as_bytes()).unwrap();
    assert_eq!(
        metrics,
        parse_bmfont(TEXT.replace('\n', "\r\n").as_bytes()).unwrap()
    );
    assert_eq!(metrics, parse_bmfont(XML.as_bytes()).unwrap());
    assert_eq!(metrics, parse_bmfont(&binary()).unwrap());
    assert_eq!(metrics.face_name, "Test \"A\" & B");
    assert_eq!(metrics.nominal_size, 16);
    assert!(metrics.packed);
    assert_eq!(
        metrics.channels,
        [Ch::Glyph, Ch::Outline, Ch::GlyphAndOutline, Ch::One]
    );
    let a = &metrics.glyphs[&65];
    assert_eq!(metrics.glyph_bearing_y_up(a), [-2., 12.]);
    assert_eq!(metrics.uv_rect(a), [0.125, 0.125, 0.375, 0.375]);
    assert_eq!(metrics.kernings[&(65, 65)], -2);
}

#[test]
fn missing_glyph_is_separate_and_validated_in_every_encoding() {
    let row = TEXT.lines().find(|s| s.starts_with("char ")).unwrap();
    let missing_row = row.replace("id=65", "id=-1");
    let xml_row = &XML[XML.find("<char ").unwrap()..XML.find("</chars>").unwrap()];
    let missing_xml = xml_row.replace("id=\"65\"", "id=\"-1\"");
    let mut expected = parse_bmfont(TEXT.as_bytes()).unwrap();
    let mut missing = expected.glyphs[&65];
    missing.id = u32::MAX;
    expected.missing_glyph = Some(missing);
    for count in 1..=2 {
        let text = TEXT
            .replace("chars count=1", &format!("chars count={}", count + 1))
            .replace(
                row,
                &format!("{row}{}", format!("\n{missing_row}").repeat(count)),
            );
        let xml = XML
            .replace(
                "<chars count=\"1\"",
                &format!("<chars count=\"{}\"", count + 1),
            )
            .replace(
                "</chars>",
                &format!("{}</chars>", missing_xml.repeat(count)),
            );
        let data = binary_with_missing(count);
        for input in [text.as_bytes(), xml.as_bytes(), &data] {
            if count == 2 {
                assert_eq!(parse_bmfont(input), Err(BmFontError::Duplicate("glyph")));
            } else {
                assert_eq!(parse_bmfont(input).unwrap(), expected);
            }
        }
    }
    for (old, new) in [("page=0", "page=1"), ("chnl=8", "chnl=16"), ("x=8", "x=64")] {
        assert!(parse_bmfont(TEXT.replace("id=65", "id=-1").replace(old, new).as_bytes()).is_err());
    }
}

#[test]
fn legacy_character_sets_are_rejected_in_every_encoding() {
    for (unicode, charset) in [(0, 0), (0, 128), (1, 128)] {
        let name = if charset == 0 { "" } else { "SHIFTJIS" };
        let text = TEXT.replace(
            "charset=\"\" unicode=1",
            &format!("charset=\"{name}\" unicode={unicode}"),
        );
        let xml = XML.replace(
            "<info ",
            &format!("<info charset='{name}' unicode='{unicode}' "),
        );
        let mut data = binary();
        data[11] = unicode << 2;
        data[12] = charset;
        for input in [text.as_bytes(), xml.as_bytes(), &data] {
            assert_eq!(parse_bmfont(input), Err(BmFontError::UnsupportedEncoding));
        }
    }
    assert_eq!(
        parse_bmfont(XML.replace("<info ", "<info charset='ANSI' ").as_bytes()),
        Err(BmFontError::UnsupportedEncoding)
    );
}

#[test]
fn optional_kerning_and_ordered_multi_page_output() {
    let input = TEXT
        .split_once("kernings")
        .unwrap()
        .0
        .replace("pages=1", "pages=2")
        .replace("page id=0", "page id=1 file=\"other.png\"\npage id=0")
        .replace("page=0", "page=1");
    let metrics = parse_bmfont(input.as_bytes()).unwrap();
    assert_eq!(metrics.pages[1].file, "other.png");
    assert!(metrics.kernings.is_empty());
    let xml = format!(
        "{}<kernings count='0'/></font>",
        XML.split_once("<kernings").unwrap().0
    );
    assert!(parse_bmfont(xml.as_bytes()).unwrap().kernings.is_empty());
}

#[test]
fn binary_rejects_truncation_bad_block_sizes_and_garbage() {
    let mut data = binary();
    for end in 0..data.len() {
        assert_eq!(
            parse_bmfont(&data[..end]).is_ok(),
            end == data.len() - 15,
            "{end}"
        );
    }
    data.push(0);
    assert!(parse_bmfont(&data).is_err());
    for (offset, byte) in [(3, 2), (4, 2), (5, 255), (8, 255), (data.len() - 15, 9)] {
        let mut bad = binary();
        bad[offset] = byte;
        assert!(parse_bmfont(&bad).is_err());
    }
    let mut bad = binary();
    let start = bad.len() - 15;
    bad.truncate(start);
    block(&mut bad, 5, &[0; 11]);
    assert!(parse_bmfont(&bad).is_err());
}

#[test]
fn xml_is_bounded_and_well_formed() {
    for (old, new) in [
        ("&amp;", "&bad;"),
        ("&amp;", "&#xD800;"),
        ("&amp;", "&#0;"),
        ("&amp;", "<"),
        ("<pages>", "<pages><pages>"),
        ("</pages>", "</chars>"),
        ("</font>", ""),
        ("<font>", "<!DOCTYPE font><font>"),
        ("id='0'", "id=0"),
        ("id='0'", "id='0'id='1'"),
        ("</font>", "</font><font/>"),
        ("<info", "<information"),
        ("</page>", "</pages>"),
    ] {
        assert!(
            parse_bmfont(XML.replace(old, new).as_bytes()).is_err(),
            "{new}"
        );
    }
    assert!(parse_bmfont(XML.replace("<pages>", &"<pages>".repeat(65536)).as_bytes()).is_err());
}

#[test]
fn rejects_invalid_fields_counts_and_unicode() {
    for (old, new) in [
        ("lineHeight=20", "lineHeight=0"),
        ("scaleW=64", "scaleW=0"),
        ("scaleH=32", "scaleH=-1"),
        ("pages=1", "pages=65"),
        ("chars count=1", "chars count=131073"),
        ("kernings count=1", "kernings count=1048577"),
        ("page=0", "page=1"),
        ("id=65", "id=1114112"),
        ("id=65", "id=55296"),
        ("id=65", "id=-2"),
        ("id=65", "id=4294967295"),
        ("unicode=1", "unicode=2"),
        ("first=65", "first=1114112"),
        ("x=8", "x=65535"),
        ("height=8", "height=29"),
        ("redChnl=1", "redChnl=5"),
        ("packed=1", "packed=2"),
        ("chars count=1", "chars count=0"),
        ("amount=-2", "amount=-2 amount=3"),
        ("size=-16", "size=bad"),
        ("png\"", "png"),
        ("xoffset=-2", ""),
        ("kernings count=1", "kernings count=2"),
    ] {
        assert!(
            parse_bmfont(TEXT.replace(old, new).as_bytes()).is_err(),
            "{old} -> {new}"
        );
    }
}

#[test]
fn duplicates_never_overwrite_metrics() {
    for (count, prefix) in [
        ("pages=1", "page "),
        ("chars count=1", "char "),
        ("kernings count=1", "kerning "),
    ] {
        let row = TEXT.lines().find(|s| s.starts_with(prefix)).unwrap();
        let bad = TEXT
            .replace(count, &count.replace('1', "2"))
            .replace(row, &format!("{row}\n{row}"));
        assert!(matches!(
            parse_bmfont(bad.as_bytes()),
            Err(BmFontError::Duplicate(_))
        ));
    }
}

#[test]
fn mixed_windows_rows_preserve_quoted_and_numeric_last_fields_at_eof() {
    let expected = parse_bmfont(TEXT.as_bytes()).unwrap();
    let mixed = TEXT
        .trim_end()
        .replace("\npage", "\r\npage")
        .replace("file=\"sprite 0.png\"\n", "file = \"sprite 0.png\"\r\n")
        .replace("count=1\n", "count=1\r\n");
    for ending in ["", "\r", "\r\n"] {
        let row = format!("{mixed}{ending}");
        assert_eq!(parse_bmfont(row.as_bytes()).unwrap(), expected);
    }
    let broken = mixed.replace("0.png\"", "0.png");
    assert!(parse_bmfont(broken.as_bytes()).is_err());
}
