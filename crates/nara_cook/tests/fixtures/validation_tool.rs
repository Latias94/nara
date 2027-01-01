//! Standalone importer used by the validation cancellation tests.
use std::{env, fs, io, path::PathBuf, thread};

fn main() -> io::Result<()> {
    let root = PathBuf::from(env::args_os().nth(1).unwrap());
    io::stdin().read_line(&mut String::new())?;
    match fs::File::create_new(root.join("first")) {
        Ok(_) => loop {
            thread::park();
        },
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    fs::write(root.join("second"), [])?;
    // The concurrent test holds this lock until the first tool has been reaped.
    fs::File::open(root.join("release"))?.lock()?;
    fs::write("out/result.bin", b"ok")?;
    println!(
        "{}",
        r#"{"protocol_version":1,"status":"ok","products":[{"kind":"raw","path":"result.bin"}],"dependencies":[],"diagnostics":[],"tool_fingerprint":"v1"}"#
    );
    Ok(())
}
