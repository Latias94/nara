use std::process::Command;

use super::*;

const WASM: &[u8] = b"\0asm\x01\0\0\0";

#[test]
fn optimizer_receives_the_wasm_paths_size_flag_and_feature_flags_in_order() {
    let root = tempfile::tempdir().unwrap();
    let wasm = root.path().join(GAME_WASM);
    let source = root.path().join("mock.rs");
    let mock = root
        .path()
        .join(format!("mock wasm-opt{}", env::consts::EXE_SUFFIX));
    fs::write(&wasm, WASM).unwrap();
    fs::write(
        &source,
        r#"
use std::{env, fs, path::Path};

fn main() {
    let args: Vec<_> = env::args_os().skip(1).collect();
    assert_eq!(args.len(), 10);
    assert_eq!(Path::new(&args[0]), Path::new(&env::current_dir().unwrap()).join("game_bg.wasm"));
    assert_eq!(args[1], "-o");
    assert_ne!(args[0], args[2]);
    assert_eq!(Path::new(&args[2]).file_name().unwrap(), "game_bg.wasm");
    assert_eq!(args[3..], [
        "-Oz", "--enable-bulk-memory", "--enable-nontrapping-float-to-int",
        "--enable-sign-ext", "--enable-mutable-globals", "--enable-reference-types",
        "--enable-multivalue",
    ]);
    let mut bytes = fs::read(&args[0]).unwrap();
    bytes.extend_from_slice(&[0, 1, 0]); // Empty custom section.
    fs::write(&args[2], bytes).unwrap();
}
"#,
    )
    .unwrap();
    let rustc = super::super::rustc_executable().unwrap();
    let compiler = Command::new(rustc)
        .arg(&source)
        .args([OsStr::new("-o"), mock.as_os_str()])
        .output()
        .unwrap();
    assert!(
        compiler.status.success(),
        "{}",
        String::from_utf8_lossy(&compiler.stderr)
    );

    let resolved = find_optimizer(Some(mock.into_os_string()))
        .unwrap()
        .unwrap();
    let manifest =
        toml::from_str("[profile.wasm-release]\ninherits = 'release'\nopt-level = 'z'\n").unwrap();
    let profile = super::super::WebBuildProfile::from_manifest(&manifest, None);
    let mut output = Vec::new();
    optimize(
        root.path(),
        &wasm,
        &resolved,
        profile.size_flag,
        &mut || false,
        &mut |event| {
            output.push(event);
        },
    )
    .unwrap_or_else(|error| panic!("{error}: {output:?}"));
    assert_eq!(fs::read(&wasm).unwrap(), [WASM, &[0, 1, 0]].concat());
}

#[test]
fn compressed_variants_round_trip_to_the_same_wasm() {
    let root = tempfile::tempdir().unwrap();
    let bytes = WASM.repeat(1024);
    let brotli = root.path().join(BROTLI_WASM);
    let gzip = root.path().join(GZIP_WASM);
    assert_eq!(
        compress(
            brotli::CompressorReader::new(
                bytes.as_slice(),
                BUFFER_SIZE,
                BROTLI_QUALITY,
                BROTLI_WINDOW,
            ),
            &brotli,
            &mut || false,
        )
        .unwrap(),
        brotli.metadata().unwrap().len(),
    );
    assert_eq!(
        compress(
            GzEncoder::new(bytes.as_slice(), Compression::best()),
            &gzip,
            &mut || false
        )
        .unwrap(),
        gzip.metadata().unwrap().len(),
    );
    let mut decoded = Vec::new();
    brotli::Decompressor::new(File::open(&brotli).unwrap(), BUFFER_SIZE)
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(decoded, bytes);
    decoded.clear();
    flate2::read::GzDecoder::new(File::open(&gzip).unwrap())
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(decoded, bytes);
}
