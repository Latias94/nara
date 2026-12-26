//! Desktop implementations for the provider traits in fret-host.
use fret_host::services::*;
use std::{
    io::Read,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_DIALOG_OUTPUT_BYTES: u64 = 64 * 1024;
const CANCEL_WAIT_BUDGET: Duration = Duration::from_millis(25);

#[derive(Debug)]
struct PendingDesktopDialog {
    id: FileDialogRequestId,
    child: Child,
    rx: Receiver<FileDialogOutcome>,
    reader: JoinHandle<()>,
}

#[derive(Debug, Default)]
pub(super) struct DesktopDialogs {
    pending: Option<PendingDesktopDialog>,
}

fn read_dialog_output(reader: impl Read) -> FileDialogOutcome {
    let mut bytes = Vec::new();
    match reader
        .take(MAX_DIALOG_OUTPUT_BYTES + 1)
        .read_to_end(&mut bytes)
    {
        Err(error) => FileDialogOutcome::Error(error.to_string()),
        Ok(_) if bytes.len() as u64 > MAX_DIALOG_OUTPUT_BYTES => {
            FileDialogOutcome::Error("System picker output exceeded size limit.".into())
        }
        Ok(_) => match String::from_utf8(bytes) {
            Err(error) => FileDialogOutcome::Error(error.to_string()),
            Ok(text) => match text.trim_end_matches(['\r', '\n']) {
                "" => FileDialogOutcome::Cancelled,
                path => FileDialogOutcome::Selected(vec![path.into()]),
            },
        },
    }
}

fn reap_dialog_child(mut child: Child, reader: JoinHandle<()>) {
    let _ = child.kill();
    let deadline = Instant::now() + CANCEL_WAIT_BUDGET;
    let mut reaped = false;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => {
                reaped = true;
                break;
            }
            Ok(None) => thread::sleep(Duration::from_millis(1)),
        }
    }
    if reaped && reader.is_finished() {
        let _ = reader.join();
        return;
    }
    let _ = thread::Builder::new()
        .name("nara-dialog-reap".into())
        .spawn(move || {
            if !reaped {
                let _ = child.wait();
            }
            let _ = reader.join();
        });
}

impl FileDialogProvider for DesktopDialogs {
    fn is_supported(&self, kind: FileDialogKind) -> bool {
        kind != FileDialogKind::OpenMultiple
    }
    fn open(&mut self, id: FileDialogRequestId, request: &FileDialogRequest) -> bool {
        if self.pending.is_some() {
            return false;
        }
        let Ok(mut child) = picker(request)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
        else {
            return false;
        };
        let output = child.stdout.take().expect("piped dialog output");
        let (tx, rx) = mpsc::channel();
        let Ok(reader) = thread::Builder::new()
            .name("nara-dialog-read".into())
            .spawn(move || {
                let _ = tx.send(read_dialog_output(output));
            })
        else {
            let _ = child.kill();
            let _ = child.try_wait();
            return false;
        };
        self.pending = Some(PendingDesktopDialog {
            id,
            child,
            rx,
            reader,
        });
        true
    }
    fn cancel(&mut self, id: FileDialogRequestId) {
        if self.pending.as_ref().is_some_and(|p| p.id == id)
            && let Some(pending) = self.pending.take()
        {
            reap_dialog_child(pending.child, pending.reader);
        }
    }
    fn poll_completed(&mut self) -> Vec<(FileDialogRequestId, FileDialogOutcome)> {
        let Some(pending) = &mut self.pending else {
            return vec![];
        };
        let status = match pending.child.try_wait() {
            Ok(None) => return vec![],
            result => result,
        };
        let outcome = match pending.rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return vec![],
            Ok(outcome)
                if status.is_ok_and(|s| {
                    s.is_some_and(|s| {
                        s.success() || (cfg!(target_os = "linux") && s.code() == Some(1))
                    })
                }) =>
            {
                outcome
            }
            _ => FileDialogOutcome::Error("System picker failed. Enter a path below.".into()),
        };
        let pending = self.pending.take().unwrap();
        let _ = pending.reader.join();
        vec![(pending.id, outcome)]
    }
}
impl Drop for DesktopDialogs {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            reap_dialog_child(pending.child, pending.reader);
        }
    }
}

#[cfg(windows)]
fn dialog_initial_dir(path: Option<&std::path::Path>) -> std::ffi::OsString {
    path.map(|path| {
        nara_core::vfs::strip_verbatim_prefix(path)
            .into_owned()
            .into_os_string()
    })
    .unwrap_or_default()
}

#[cfg(windows)]
fn picker(request: &FileDialogRequest) -> Command {
    use std::os::windows::process::CommandExt;
    // Only constant code is evaluated. Project paths are passed as data.
    let mut cmd = Command::new(
        std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_default())
            .join("System32/WindowsPowerShell/v1.0/powershell.exe"),
    );
    cmd.creation_flags(0x08000000).args(["-NoProfile","-STA","-NonInteractive","-Command",r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$folder = $env:NARA_KIND -eq 'PickFolder'
if ($folder) {
    $dialog = [Windows.Forms.FolderBrowserDialog]::new()
    $dialog.Description = $env:NARA_TITLE
    $dialog.ShowNewFolderButton = $false
} else {
    if ($env:NARA_KIND -eq 'Save') {
        $dialog = [Windows.Forms.SaveFileDialog]::new()
        $dialog.FileName = $env:NARA_NAME
        $dialog.DefaultExt = 'scene.ron'
    } else { $dialog = [Windows.Forms.OpenFileDialog]::new() }
    $dialog.Title = $env:NARA_TITLE
    $dialog.InitialDirectory = $env:NARA_DIR
    $dialog.Filter = 'Nara Scene (*.scene.ron)|*.scene.ron'
}
if ($dialog.ShowDialog() -eq 'OK') {
    if ($folder) { [Console]::Write($dialog.SelectedPath) } else { [Console]::Write($dialog.FileName) }
}
$dialog.Dispose()
"#]).env("NARA_KIND",format!("{:?}",request.kind())).env("NARA_TITLE",request.title().unwrap_or_default()).env("NARA_NAME",request.default_name().unwrap_or_default()).env("NARA_DIR",dialog_initial_dir(request.default_directory()));
    cmd
}

#[cfg(target_os = "linux")]
fn picker(request: &FileDialogRequest) -> Command {
    let mut cmd = Command::new("zenity");
    cmd.args([
        "--file-selection",
        "--title",
        request.title().unwrap_or_default(),
    ]);
    if request.kind() == FileDialogKind::PickFolder {
        cmd.arg("--directory");
    } else {
        cmd.arg("--file-filter=*.scene.ron");
        if request.kind() == FileDialogKind::Save {
            cmd.arg("--save");
        }
        if let Some(dir) = request.default_directory() {
            cmd.arg("--filename")
                .arg(dir.join(request.default_name().unwrap_or_default()));
        }
    }
    cmd
}

#[cfg(target_os = "macos")]
fn picker(request: &FileDialogRequest) -> Command {
    let mut cmd = Command::new("osascript");
    let script = match request.kind() {
        FileDialogKind::PickFolder => "choose folder",
        FileDialogKind::Save => "choose file name default name \"New.scene.ron\"",
        _ => "choose file of type {\"ron\"}",
    };
    cmd.args([
        "-e",
        &format!(
            "try\nreturn POSIX path of ({script})\non error number -128\nreturn \"\"\nend try"
        ),
    ]);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_dialog_reader_decodes_paths_and_rejects_oversized_stdout() {
        assert_eq!(
            read_dialog_output(&b"C:\\proj\\main.scene.ron\r\n"[..]),
            FileDialogOutcome::Selected(vec![std::path::PathBuf::from("C:\\proj\\main.scene.ron")])
        );
        assert_eq!(
            read_dialog_output(&b"\r\n"[..]),
            FileDialogOutcome::Cancelled
        );
        let huge = vec![b'a'; (MAX_DIALOG_OUTPUT_BYTES + 1) as usize];
        assert!(matches!(
            read_dialog_output(huge.as_slice()),
            FileDialogOutcome::Error(_)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn dialog_initial_dir_strips_verbatim_prefixes_preserving_unc() {
        use std::path::Path;

        assert_eq!(
            dialog_initial_dir(Some(Path::new(r"\\?\D:\engine\project"))),
            std::ffi::OsStr::new(r"D:\engine\project")
        );
        assert_eq!(
            dialog_initial_dir(Some(Path::new(r"\\?\UNC\server\share\project"))),
            std::ffi::OsStr::new(r"\\server\share\project")
        );
        assert_eq!(dialog_initial_dir(None), std::ffi::OsStr::new(""));
    }
}
