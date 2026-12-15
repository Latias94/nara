use nara_project::workflow::mcp::McpOptions;

use super::{Arguments, Command, unknown_option};

pub(super) fn parse_mcp(mut arguments: Arguments) -> Result<Command, String> {
    if !arguments.next().is_some_and(|action| action == "serve") {
        return Err("mcp requires `serve [project]`".into());
    }
    let mut options = McpOptions::default();
    while let Some(option) = arguments.next_project_option()? {
        match option.to_str() {
            Some("--trusted") if !options.trusted => options.trusted = true,
            Some("--editor-ipc") if !options.editor_ipc => options.editor_ipc = true,
            _ => return Err(unknown_option(&option)),
        }
    }
    if options.editor_ipc && !options.trusted {
        return Err("--editor-ipc requires --trusted".into());
    }
    Ok(Command::Mcp {
        project: arguments.project(),
        options,
    })
}
