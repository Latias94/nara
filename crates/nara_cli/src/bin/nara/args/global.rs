use super::{
    Arguments, OsString, PathBuf, inline_flag, inline_value, text_arg, unknown_option, value_path,
};
#[derive(Default, Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Format {
    #[default]
    Human,
    Short,
    Json,
    JsonLines,
}
#[derive(Default, Debug)]
pub(crate) struct Global {
    pub project: Option<PathBuf>,
    pub trusted: bool,
    pub format: Format,
    pub color: Option<bool>,
    pub quiet: bool,
    pub verbose: bool,
    pub deny_warnings: bool,
}
impl Global {
    pub fn machine(&self) -> bool {
        matches!(self.format, Format::Json | Format::JsonLines)
    }
    pub(super) fn split(
        &mut self,
        input: impl IntoIterator<Item = OsString>,
    ) -> Result<Arguments, String> {
        let mut tokens = Vec::new();
        let args: Vec<_> = input.into_iter().collect();
        // Keep usage errors machine-readable even if a malformed flag precedes the format.
        let mut preview = args.iter().take_while(|arg| *arg != "--");
        while let Some(arg) = preview.next() {
            match arg.to_str() {
                Some("--json" | "--message-format=json") => self.format = Format::Json,
                Some("--message-format=json-lines") => self.format = Format::JsonLines,
                Some("--message-format") => match preview.next().and_then(|arg| arg.to_str()) {
                    Some("json") => self.format = Format::Json,
                    Some("json-lines") => self.format = Format::JsonLines,
                    _ => {}
                },
                _ => {}
            }
        }
        let mut args = args.into_iter();
        let mut seen = std::collections::BTreeSet::new();
        while let Some(arg) = args.next() {
            if arg == "--" {
                tokens.push(arg);
                tokens.extend(args);
                break;
            }
            let inline = inline_flag(&arg);
            let Some(flag) = inline.or_else(|| arg.to_str()) else {
                tokens.push(arg);
                continue;
            };
            let key = match flag {
                "--json" | "--message-format" => "--message-format",
                "--quiet" | "-q" | "--verbose" | "-v" => "verbosity",
                "--trusted" | "--deny-warnings" | "--project" | "--color" => flag,
                _ => {
                    tokens.push(arg);
                    continue;
                }
            };
            if !seen.insert(key.to_owned())
                || inline.is_some() && !matches!(flag, "--project" | "--message-format" | "--color")
            {
                return Err(unknown_option(&arg));
            }
            let mut values = inline
                .map(|name| inline_value(&arg, name))
                .into_iter()
                .chain(args.by_ref());
            match flag {
                "--json" => self.format = Format::Json,
                "--message-format" => {
                    self.format = match text_arg(&mut values, flag)?.as_str() {
                        "human" => Format::Human,
                        "short" => Format::Short,
                        "json" => Format::Json,
                        "json-lines" => Format::JsonLines,
                        _ => {
                            return Err(
                                "expected --message-format human|short|json|json-lines".into()
                            );
                        }
                    }
                }
                "--project" => self.project = Some(value_path(&mut values, flag)?),
                "--color" => {
                    self.color = match text_arg(&mut values, flag)?.as_str() {
                        "auto" => None,
                        "always" => Some(true),
                        "never" => Some(false),
                        _ => return Err("expected --color auto|always|never".into()),
                    }
                }
                "--trusted" => self.trusted = true,
                "--deny-warnings" => self.deny_warnings = true,
                "-q" | "--quiet" => self.quiet = true,
                "-v" | "--verbose" => self.verbose = true,
                _ => unreachable!(),
            }
        }
        Ok(Arguments {
            tokens: tokens.into_iter(),
            inline_value: None,
            project: self.project.clone(),
            trusted: self.trusted,
        })
    }
}
