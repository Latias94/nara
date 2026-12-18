//! Desktop implementations for the provider traits in fret-host.
use fret_host::services::*;
use std::{
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
};

#[derive(Debug, Default)]
pub(super) struct DesktopDialogs {
    pending: Option<(FileDialogRequestId, Child, Receiver<FileDialogOutcome>)>,
}

impl FileDialogProvider for DesktopDialogs {
    fn is_supported(&self, kind: FileDialogKind) -> bool {
        kind != FileDialogKind::OpenMultiple
    }
    fn open(&mut self, id: FileDialogRequestId, request: &FileDialogRequest) -> bool {
        use std::io::Read as _;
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
        let mut output = child.stdout.take().expect("piped dialog output");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut text = String::new();
            let result = match output.read_to_string(&mut text) {
                Err(error) => FileDialogOutcome::Error(error.to_string()),
                Ok(_) => match text.trim_end_matches(['\r', '\n']) {
                    "" => FileDialogOutcome::Cancelled,
                    path => FileDialogOutcome::Selected(vec![path.into()]),
                },
            };
            let _ = tx.send(result);
        });
        self.pending = Some((id, child, rx));
        true
    }
    fn cancel(&mut self, id: FileDialogRequestId) {
        if self.pending.as_ref().is_some_and(|p| p.0 == id)
            && let Some((_, mut child, _)) = self.pending.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    fn poll_completed(&mut self) -> Vec<(FileDialogRequestId, FileDialogOutcome)> {
        let Some((_, child, rx)) = &mut self.pending else {
            return vec![];
        };
        let status = match child.try_wait() {
            Ok(None) => return vec![],
            result => result,
        };
        let outcome = match rx.try_recv() {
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
        let (id, _, _) = self.pending.take().unwrap();
        vec![(id, outcome)]
    }
}
impl Drop for DesktopDialogs {
    fn drop(&mut self) {
        if let Some((id, _, _)) = &self.pending {
            self.cancel(*id);
        }
    }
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
"#]).env("NARA_KIND",format!("{:?}",request.kind())).env("NARA_TITLE",request.title().unwrap_or_default()).env("NARA_NAME",request.default_name().unwrap_or_default()).env("NARA_DIR",request.default_directory().unwrap_or(std::path::Path::new("")).as_os_str().to_string_lossy().trim_start_matches(r"\\?\"));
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
