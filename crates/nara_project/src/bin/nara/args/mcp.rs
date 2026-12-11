use std::ffi::OsString;

use nara_project::workflow::mcp::McpOptions;

use super::{Command, project_arg, unknown_option};

pub(super) fn parse_mcp(arguments: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let mut arguments = arguments.peekable();
    if !arguments.next().is_some_and(|action| action == "serve") {
        return Err("mcp requires `serve [project]`".into());
    }
    let project = project_arg(&mut arguments);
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
