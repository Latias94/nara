use std::fmt::Write as _;

use super::*;

fn round_trip(names: &[&str], sources: &[&str]) -> EncodedPool {
    let encoded = encode(sources).expect("encode succeeds");
    verify(&encoded, names, sources).expect("round-trip matches byte-for-byte");
    encoded
}

#[test]
fn empty_catalog_and_empty_strings() {
    let empty = round_trip(&[], &[]);
    assert!(empty.pool.is_empty());
    assert!(empty.ops.is_empty());
    assert_eq!(empty.offsets, vec![0]);

    let blanks = round_trip(&["A", "B", "C"], &["", "", ""]);
    assert!(blanks.pool.is_empty());
    assert!(blanks.ops.is_empty());
    assert_eq!(blanks.offsets, vec![0, 0, 0, 0]);
}

#[test]
fn identical_and_single_variant_share_pool() {
    let shader = "struct S {\n    a: f32,\n}\n\nfn main() {\n    let x = 1.0;\n}\n";
    let single = round_trip(&["ONLY"], &[shader]);
    assert_eq!(single.pool, shader);

    let dup = round_trip(&["A", "B", "C"], &[shader, shader, shader]);
    assert_eq!(dup.pool, shader);
    assert!(dup.pool.len() + dup.ops.len() < shader.len() * 3);
}

#[test]
fn handles_insertions_deletions_utf8_crlf_and_missing_trailing_newline() {
    let base =
        "// Café shader\r\nfn a() {\r\n    let x = 1;\r\n}\r\nfn b() {\r\n    let y = 2;\r\n}\r\n";
    let inserted = "// Café shader\r\n// 日本語コメント\nfn a() {\r\n    let x = 1;\r\n    let z = 3;\r\n}\r\nfn b() {\r\n    let y = 2;\r\n}";
    let deleted = "fn b() {\r\n    let y = 2;\r\n}";
    let single_line = "const K: u32 = 42;";

    round_trip(
        &["BASE", "INS", "DEL", "ONE", "EMPTY"],
        &[base, inserted, deleted, single_line, ""],
    );
}

#[test]
fn supports_large_offsets_above_65535_and_coalesces_runs() {
    let mut base = String::new();
    for i in 0..2_500 {
        let _ = writeln!(base, "const LINE_{i:04}: u32 = {i}u;");
    }
    assert!(base.len() > 65_535);

    let mut variant = String::from("// header\n");
    variant.push_str(&base[..30_000]);
    variant.push_str(&base[30_000..]);
    variant.push_str("const TAIL: u32 = 99999u;\n");
    // Slice at a line boundary near the tail so the offset itself exceeds 65_535.
    let split = base[70_000..].find('\n').unwrap() + 70_001;
    let tail_only = &base[split..];

    let encoded = round_trip(&["BASE", "VAR", "TAIL"], &[&base, &variant, tail_only]);
    assert!(encoded.pool.len() > 70_000);
    // Tail variant should reference a single coalesced span (decoded_len + offset + len <= 12 bytes).
    let tail_ops_len = (encoded.offsets[3] - encoded.offsets[2]) as usize;
    assert!(
        tail_ops_len <= 12,
        "expected single coalesced span, got {tail_ops_len} bytes"
    );
}

#[test]
fn encoding_is_deterministic_across_repeated_calls() {
    let sources = [
        "fn f() {\n    return 1;\n}\n",
        "fn f() {\n    return 1;\n}\nfn g() {\n    return 2;\n}\n",
        "fn g() {\n    return 2;\n}\nfn h() {\n    return 3;\n}\n",
        "fn h() {\n    return 3;\n}\n",
    ];
    let first = encode(&sources).unwrap();
    for _ in 0..8 {
        assert_eq!(encode(&sources).unwrap(), first);
    }
}

#[test]
fn verify_rejects_corrupted_stream_and_mismatched_lengths() {
    let sources = ["fn a() {\n}\n", "fn b() {\n}\n"];
    let mut encoded = encode(&sources).unwrap();
    encoded.pool = encoded.pool.replace("fn a", "fn x");
    let err = verify(&encoded, &["A", "B"], &sources).unwrap_err();
    assert!(err.contains("A"), "{err}");

    let clean = encode(&sources).unwrap();
    assert!(verify(&clean, &["A"], &sources).is_err());
}
