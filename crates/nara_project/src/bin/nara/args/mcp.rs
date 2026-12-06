use std::{ffi::OsString, path::PathBuf};

use nara_project::workflow::mcp::McpOptions;

use super::{Command, unknown_option, value_path};

pub(super) fn parse_mcp(
    action: PathBuf,
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<Command, String> {
    if action.as_os_str() != "serve" {
        return Err("mcp requires `serve <project>`".into());
    }
    let project = value_path(&mut arguments, "project directory")?;
    let mut options = McpOptions::default();
    for option in arguments {
        match option.to_str() {
            Some("--trusted") if !options.trusted => options.trusted = true,
            Some("--editor-ipc") if !options.editor_ipc => options.editor_ipc = true,
            _ => return Err(unknown_option(&option)),
        }
    }
    if options.editor_ipc && !options.trusted {
        return Err("--editor-ipc requires --trusted".into());
    }
    Ok(Command::Mcp { project, options })
}
