//! Standalone std-only JSON-lines peer for the integration suite.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, Write},
    process::Command,
    thread,
    time::Duration,
};

fn hang() -> ! {
    // Keep the child alive across spurious wakes, with a finite orphan watchdog.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
        thread::park_timeout(remaining);
    }
    std::process::exit(99)
}
fn main() {
    if std::env::args().nth(1).as_deref() == Some("descendant") {
        let child = File::create("child.lock").unwrap();
        child.lock().unwrap();
        fs::write("ready", b"ready").unwrap();
        hang();
    }
    let lock = File::create("active.lock").unwrap();
    lock.lock().unwrap();
    let mut calls = OpenOptions::new()
        .create(true)
        .append(true)
        .open("calls")
        .unwrap();
    writeln!(calls, "spawn").unwrap();
    eprintln!("helper stderr");
    let mut late = None;
    let mut delayed = Vec::new();
    for line in io::stdin().lock().lines() {
        let line = line.unwrap();
        // Echo the host's opaque fence. The fixture accepts its canonical JSON encoding.
        let (head, body) = line.split_once(",\"body\":").unwrap();
        let operation = body.split('"').nth(3).unwrap();
        writeln!(calls, "{operation}").unwrap();
        let mode = fs::read_to_string("mode").unwrap();
        let send = |fields: &str| {
            println!("{head},\"body\":{{\"operation\":\"{operation}\",{fields}}}}}");
        };
        match operation {
            "hello" => {
                let version = if mode == "version" { 2 } else { 1 };
                let project = if mode == "identity" { "other" } else { "game" };
                send(&format!(
                    "\"protocol_major\":{version},\"project_identity\":\"{project}\""
                ));
            }
            "describe" => {
                let manifest = fs::read_to_string("descriptor").unwrap();
                send(&format!(
                    "\"project_identity\":\"game\",\"manifest\":{manifest}"
                ));
            }
            "query" => match mode.as_str() {
                "hang" => {
                    let _descendant = Command::new(std::env::current_exe().unwrap())
                        .arg("descendant")
                        .spawn()
                        .unwrap();
                    hang();
                }
                "crash" => std::process::exit(17),
                "oversize" => println!("{}", "x".repeat(300_000)),
                "sized" => {
                    let query = body.split('"').nth(7).unwrap();
                    let (label, size) = query.split_once(':').unwrap();
                    let size: usize = size.parse().unwrap();
                    let mut frame =
                        format!("{head},\"body\":{{\"operation\":\"query\",\"view\":\"{label}");
                    let suffix = "\"}}";
                    frame.push_str(&"x".repeat(size - frame.len() - suffix.len()));
                    frame.push_str(suffix);
                    if label == "cancelled" {
                        delayed.push(frame);
                    } else {
                        for old in delayed.drain(..) {
                            println!("{old}");
                        }
                        println!("{frame}");
                    }
                }
                "late" if body.contains("first") => late = Some(head.to_owned()),
                _ => {
                    if let Some(old) = late.take() {
                        println!("{old},\"body\":{{\"operation\":\"query\",\"view\":false}}}}");
                    }
                    send("\"view\":true");
                    send("\"view\":false");
                }
            },
            "validate" => send(&format!(
                "\"diagnostics\":{}",
                fs::read_to_string("diagnostics").unwrap()
            )),
            "plan" => {
                let scope = body
                    .split_once("\"scope\":")
                    .unwrap()
                    .1
                    .strip_suffix("}}")
                    .unwrap();
                let target = if mode == "escape" { "other" } else { "vault" };
                send(&format!(
                    "\"scope\":{scope},\"edits\":[{{\"target\":\"{target}\",\"permission\":\"write\",\"value\":7}}]"
                ));
            }
            "status" => {
                let original = body
                    .split_once("\"original\":")
                    .unwrap()
                    .1
                    .strip_suffix("}}")
                    .unwrap();
                send(&format!("\"original\":{original},\"status\":\"committed\""));
            }
            "cancel" => (),
            "retire" if mode == "ignore" => hang(),
            "retire" => return,
            _ => panic!("unknown operation"),
        }
        io::stdout().flush().unwrap();
    }
}
