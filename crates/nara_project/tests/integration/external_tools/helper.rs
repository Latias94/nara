// Standalone std-only fixture. Keeping libtest off stdout makes the JSON frame exact.
use std::{
    env, fs,
    io::{self, Read, Write},
    path::PathBuf,
};

fn main() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let log = PathBuf::from(args.next().unwrap());
    let mode = args.next().unwrap();
    let mut calls = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(log.join("calls"))?;
    let lock = fs::File::create(log.join("active.lock"))?;
    lock.lock()?;
    writeln!(calls, "{}", env::current_dir()?.display())?;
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
        _ => {}
    }
    let mut request = Vec::new();
    io::stdin().read_to_end(&mut request)?;
    fs::write(log.join("request"), request)?;
    let source = fs::read_dir("in")?.next().unwrap()?.path();
    fs::write("out/result.bin", fs::read(&source)?)?;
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
    io::stdout().write_all(&fs::read(log.join("response"))?)
}
