// Standalone std-only fixture. Keeping libtest off stdout makes the JSON frame exact.
use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            fs::create_dir_all(&target)?;
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let log = PathBuf::from(args.next().unwrap());
    let mode = args.next().unwrap();
    let mut calls = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(log.join("calls"))?;
    let mut exes = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(log.join("exes"))?;
    let mut builds = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(log.join("builds"))?;
    let lock = fs::File::create(log.join("active.lock"))?;
    lock.lock()?;
    writeln!(calls, "{}", env::current_dir()?.display())?;
    writeln!(exes, "{}", env::current_exe()?.display())?;
    let build_tag = if cfg!(tool_v2) { "v2" } else { "v1" };
    writeln!(builds, "{build_tag}")?;
    match mode.to_str().unwrap() {
        "hang" => loop {
            std::thread::park();
        },
        "stdout" => {
            io::stdout().write_all(&[b'x'; 32 * 1024])?;
            return Ok(());
        }
        "stderr" => {
            io::stderr().write_all(&[b'x'; 32 * 1024])?;
            return Ok(());
        }
        "exit" => {
            eprintln!("deliberate failure");
            std::process::exit(17);
        }
        "duplex" => {
            io::stderr().write_all(&vec![b'w'; 128 * 1024])?;
        }
        "mutate_companion" => {
            let mut companion = fs::File::create(log.join("assets/words.bin"))?;
            companion.write_all(b"mutated-during-import")?;
            // Cross even a two-second filesystem tick after the importer started.
            companion.set_modified(SystemTime::now() + Duration::from_secs(3))?;
        }
        "mutate_companion_fast" => {
            // Zero sleep + identical byte length ("initial" -> "changed"): tests pre-spawn digest
            // comparison even inside the exact same coarse filesystem mtime tick!
            fs::write(log.join("assets/words.bin"), b"changed")?;
        }
        "mutate_companion_meta" => {
            // Mutate companion .meta bytes (comment change preserving UUID) with zero sleep.
            let meta_path = log.join("assets/words.bin.meta");
            let current = fs::read_to_string(&meta_path)?;
            fs::write(&meta_path, format!("{current}\n// mutated\n"))?;
        }
        _ => {}
    }
    let mut request = Vec::new();
    io::stdin().read_to_end(&mut request)?;
    fs::write(log.join("request"), request)?;
    let source = fs::read_dir("in")?.next().unwrap()?.path();
    let source_name = source
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_owned();
    let per_source_outputs = log.join(format!("outputs.{source_name}"));
    let shared_outputs = log.join("outputs");
    if per_source_outputs.is_dir() {
        copy_tree(&per_source_outputs, Path::new("out"))?;
    } else if shared_outputs.is_dir() {
        copy_tree(&shared_outputs, Path::new("out"))?;
    } else {
        fs::write("out/result.bin", fs::read(&source)?)?;
    }
    if mode == "escape" {
        fs::write("escape.bin", b"outside")?;
    }
    if mode == "hardlink" {
        fs::hard_link(&source, "out/link.bin")?;
    }
    #[cfg(unix)]
    if mode == "symlink" {
        std::os::unix::fs::symlink("../in", "out/link")?;
    }
    let per_source_response = log.join(format!("response.{source_name}"));
    let response_path = if per_source_response.is_file() {
        per_source_response
    } else {
        log.join("response")
    };
    io::stdout().write_all(&fs::read(response_path)?)
}
