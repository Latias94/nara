use std::process::Command;

use super::*;
use crate::{
    cargo::{BuildRequest, build_interruptible_in_profile},
    process::ProjectTrust,
};

const WASM: &[u8] = b"\0asm\x01\0\0\0";

#[test]
fn page_reports_decoded_wasm_bytes_without_rewriting_the_title() {
    let root = tempfile::tempdir().unwrap();
    let page = root.path().join("index.html");
    fs::write(&page, super::super::game_page("{wasm_bytes}", None)).unwrap();
    record_wasm_size(root.path(), 12345).unwrap();
    let html = fs::read_to_string(page).unwrap();
    assert!(html.contains(r#"data-wasm-bytes="12345""#));
    assert!(html.contains("<title>{wasm_bytes}</title>"));
}

#[test]
fn bindgen_strips_metadata_only_without_binaryen() {
    let input = Path::new("game.wasm");
    let staging = Path::new("bundle");
    let fallback = bindgen_arguments(input, staging, false);
    let optimized = bindgen_arguments(input, staging, true);
    for flag in ["--remove-name-section", "--remove-producers-section"] {
        assert!(fallback.iter().any(|arg| arg == flag));
        assert!(!optimized.iter().any(|arg| arg == flag));
    }
    for args in [fallback, optimized] {
        assert_eq!(args.last().unwrap(), input.as_os_str());
        assert_eq!(args[..3], ["--target", "web", "--no-typescript"]);
    }
}

#[test]
fn cargo_profile_override_and_web_optimizer_arguments() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().canonicalize().unwrap();
    fs::create_dir(project.join(".cargo")).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = 'wasm-opt-profile-fixture'\nversion = '0.1.0'\n\n[workspace]\n\n\
         [[bin]]\nname = 'wasm-opt-profile-fixture'\npath = 'main.rs'\n\n\
         [profile.wasm-release]\ninherits = 'release'\nopt-level = 's'\n",
    )
    .unwrap();
    fs::write(
        project.join(".cargo").join("config.toml"),
        "[profile.wasm-release]\nopt-level = 'z'\n",
    )
    .unwrap();
    fs::write(project.join("main.rs"), "fn main() {}\n").unwrap();
    let package = "wasm-opt-profile-fixture";
    let request = BuildRequest::new(&project, package, package);
    let mut output = Vec::new();
    let profile =
        super::super::build_profile(&project, package, &mut |event| output.push(event)).unwrap();
    let artifact = build_interruptible_in_profile(
        &request,
        profile,
        &[],
        ProjectTrust::Trusted,
        || false,
        |event| output.push(event),
    )
    .unwrap_or_else(|error| panic!("{error}: {output:?}"));

    assert_eq!(artifact.opt_level.as_deref(), Some("z"));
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
    assert_eq!(args.len(), 15);
    assert_eq!(
        fs::canonicalize(&args[0]).unwrap(),
        fs::canonicalize(env::current_dir().unwrap().join("game_bg.wasm")).unwrap()
    );
    assert_eq!(args[1], "-o");
    assert_ne!(args[0], args[2]);
    assert_eq!(Path::new(&args[2]).file_name().unwrap(), "game_bg.wasm");
    assert_eq!(args[3..], [
        "--remove-unused-module-elements", "--duplicate-function-elimination", "--vacuum",
        "--strip-debug", "--strip-dwarf", "--strip-producers",
        "--enable-bulk-memory", "--enable-nontrapping-float-to-int",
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
    optimize(root.path(), &wasm, &resolved, &mut || false, &mut |event| {
        output.push(event);
    })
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

#[test]
fn oversized_html_is_rejected_before_size_rewrite() {
    let root = tempfile::tempdir().unwrap();
    let page = root.path().join("index.html");
    let len = super::super::MAX_HTML_BYTES as u64 + 1;
    File::create(&page).unwrap().set_len(len).unwrap();
    assert_eq!(
        record_wasm_size(root.path(), 1).unwrap_err().kind(),
        io::ErrorKind::FileTooLarge
    );
    assert_eq!(page.metadata().unwrap().len(), len);
}
