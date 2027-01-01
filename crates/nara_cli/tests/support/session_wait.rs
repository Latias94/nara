use super::*;
use nara_cook::process::OutputStream;
use std::{io::Write as _, process::Command, thread};

#[path = "process.rs"]
mod process;

const ROLE: &str = "NARA_TEST_WAIT_ROLE";
const TEST: &str = "cli::session::tests::wait_error_survives_stderr_backpressure";

#[test]
fn wait_error_survives_stderr_backpressure() {
    match env::var(ROLE).as_deref() {
        Ok("game") => {
            // Keep a lock and the process alive until the supervisor terminates us.
            let lock = fs::File::create("game.lock").unwrap();
            lock.lock().unwrap();
            writeln!(io::stdout(), "ready").unwrap();
            io::stdout().flush().unwrap();
            io::copy(&mut io::stdin(), &mut io::sink()).unwrap();
        }
        Ok("supervisor") => exercise_wait_failure(),
        _ => {
            let tmp = tempfile::tempdir().unwrap();
            let output = process::Process::backpressure(
                Command::new(env::current_exe().unwrap())
                    .current_dir(tmp.path())
                    .env(ROLE, "supervisor")
                    .args(["--exact", TEST, "--nocapture"]),
            )
            .finish(Duration::from_secs(10));
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("wait error propagated"));
            assert!(String::from_utf8_lossy(&output.stderr).contains("wait-log"));
        }
    }
}

fn exercise_wait_failure() {
    let global = Global::default();
    let console = WorkflowConsole::start(&global).unwrap();
    let mut stdin = None;
    let mut child = SupervisedProcess::spawn_with_stdin(
        &env::current_dir().unwrap(),
        &env::current_exe().unwrap(),
        &["--exact".into(), TEST.into(), "--nocapture".into()],
        &[(ROLE, "game".as_ref())],
        |pipe| {
            stdin = Some(pipe);
            Ok(())
        },
    )
    .unwrap();
    let error = wait_for_game(console, &AtomicBool::new(false), true, move |emit| {
        let mut stdout = Vec::new();
        loop {
            // Inject an I/O failure in the real pipe drain while the child owns the lock.
            let status = child.poll_raw(
                |bytes| {
                    stdout.extend_from_slice(bytes);
                    if !stdout.windows(5).any(|word| word == b"ready") {
                        return Ok(());
                    }
                    for _ in 0..256 {
                        emit(OutputLine {
                            stream: OutputStream::Stderr,
                            text: "wait-log ".repeat(1024),
                        });
                    }
                    Err(io::Error::other("wait failed"))
                },
                |_| Ok(()),
            )?;
            assert!(status.is_none(), "game exited before the injected failure");
            thread::park_timeout(Duration::from_millis(2));
        }
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "wait failed");
    fs::File::open("game.lock")
        .unwrap()
        .try_lock()
        .expect("game survived failed wait");
    drop(stdin);
    println!("wait error propagated");
}
