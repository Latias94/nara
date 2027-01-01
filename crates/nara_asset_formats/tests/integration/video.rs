use nara_asset_core::AssetProductRef;
use nara_asset_formats::video::*;
fn layout() -> CookedVideoLayout {
    CookedVideoLayout {
        duration_us: 80000,
        logical_webm_len: 6,
        tracks: vec![VideoTrack {
            number: 1,
            codec: 1,
            depth: 8,
            coded: [641, 359],
            display: [640, 358],
            rect: [1, 1, 640, 358],
            private: vec![1, 2, 3],
            language: "en".into(),
            ..Default::default()
        }],
        cues: vec![
            VideoCue {
                pts_us: 0,
                cluster_offset: 0,
                relative_offset: 0,
                track_number: 1,
            },
            VideoCue {
                pts_us: 40000,
                cluster_offset: 4,
                relative_offset: 0,
                track_number: 1,
            },
        ],
        ..Default::default()
    }
}
#[test]
fn inline_prefix_and_malformed() {
    let l = layout();
    let b = l.encode(b"abcdef").unwrap();
    let n = b.len() - 6;
    let inspect = |b: &[u8]| CookedVideoLayout::inspect_prefix(b, (n + 6) as u64);
    assert_eq!(inspect(&b[..n]).unwrap(), l);
    assert_eq!(l.seek_point(39999).unwrap().cluster_offset, 0);
    assert_eq!(l.seek_point(40000).unwrap().cluster_offset, 4);
    for i in 0..n {
        assert!(inspect(&b[..i]).is_err(), "{i}")
    }
    for i in [
        0,
        4,
        6,
        8,
        12,
        24,
        32,
        36,
        40,
        44,
        48,
        52,
        56,
        60,
        64,
        72,
        80 + 4,
        80 + 5,
        80 + 7,
        80 + 8,
        80 + 24,
        80 + 40,
        80 + 42,
        80 + 47,
        80 + 76,
        80 + 80,
        80 + 84,
        80 + 92,
        176 + 8,
        176 + 24,
        176 + 28,
    ] {
        let mut bad = b.clone();
        bad[i] ^= 255;
        assert!(inspect(&bad).is_err(), "{i}")
    }
    let mut d = l.clone();
    d.tracks.push(d.tracks[0].clone());
    assert!(d.encode(b"abcdef").is_err());
    d = l;
    d.cues.reverse();
    assert!(d.encode(b"abcdef").is_err())
}
#[test]
fn segmented() {
    let mut l = layout();
    let id = "0193a100-1111-7000-8000-000000000701".parse().unwrap();
    l.poster = Some(AssetProductRef::primary(id));
    for i in 0..2 {
        l.segments.push(VideoSegment {
            logical_offset: i * 3,
            length: 3,
            reference: AssetProductRef::named(id, &format!("video/chunk/{i:04}")).unwrap(),
        })
    }
    let b = l.encode(&[]).unwrap();
    assert_eq!(
        CookedVideoLayout::inspect_prefix(&b, b.len() as u64).unwrap(),
        l
    );
    assert_eq!(l.locate_segment(3), Some(&l.segments[1]));
    assert!(l.locate_segment(6).is_none());
    for x in [0, 2, 4, u64::MAX] {
        l.segments[1].logical_offset = x;
        assert!(l.encode(&[]).is_err())
    }
    l.segments[1].logical_offset = 3;
    l.segments[1].reference = l.segments[0].reference;
    assert!(l.encode(&[]).is_err());
}
