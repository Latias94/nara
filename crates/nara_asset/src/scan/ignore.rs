use std::{io, path::Path};

use crate::{
    classification::dot_suffixes,
    source::{ASSET_IGNORE_FILENAME, read_bounded},
};

use super::{
    AssetScanError, AssetScanOptions, AssetSourcePath, SourceDirectory, VfsPath, io_error,
};

const MAX_IGNORE_FILE_BYTES: u64 = 256 * 1024;

#[derive(Debug, Default)]
pub(crate) struct IgnoreRules {
    project: Vec<IgnorePattern>,
    roots: Vec<(AssetSourcePath, Vec<IgnorePattern>)>,
}

impl IgnoreRules {
    pub(super) fn new(options: &AssetScanOptions) -> Result<Self, AssetScanError> {
        let mut rules = Self::default();
        for pattern in &options.ignore_patterns {
            rules
                .project
                .extend(IgnorePattern::parse(pattern).map_err(|source| {
                    AssetScanError::InvalidIgnorePattern {
                        pattern: pattern.clone(),
                        source,
                    }
                })?);
        }
        Ok(rules)
    }

    pub(super) fn read_file(
        &mut self,
        directory: &SourceDirectory,
        path: &Path,
        root: Option<&AssetSourcePath>,
    ) -> Result<(), AssetScanError> {
        let path = path.join(ASSET_IGNORE_FILENAME);
        let read_error = |error| io_error("read asset ignore file", &path, error);
        let file = match directory.open_file(ASSET_IGNORE_FILENAME) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(read_error(error)),
        };
        let bytes = read_bounded(file, MAX_IGNORE_FILE_BYTES).map_err(read_error)?;
        let text = str::from_utf8(&bytes)
            .map_err(|error| read_error(io::Error::new(io::ErrorKind::InvalidData, error)))?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut patterns = Vec::new();
        for (index, line) in text.lines().enumerate() {
            patterns.extend(IgnorePattern::parse(line).map_err(|error| {
                io_error(
                    "parse asset ignore file",
                    &path,
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("line {}: {error}", index + 1),
                    ),
                )
            })?);
        }
        if let Some(root) = root {
            self.roots.push((root.clone(), patterns));
        } else {
            self.project.extend(patterns);
        }
        Ok(())
    }

    pub(crate) fn matches(&self, path: &str, directory: bool) -> bool {
        self.project
            .iter()
            .any(|rule| rule.matches(path, directory))
            || self.roots.iter().any(|(root, patterns)| {
                relative_to(path, root.as_str()).is_some_and(|relative| {
                    patterns
                        .iter()
                        .any(|rule| rule.matches(relative, directory))
                })
            })
    }
}

#[derive(Debug)]
enum IgnorePattern {
    Directory(String),
    Extension(String),
    File(String),
}

impl IgnorePattern {
    fn parse(pattern: &str) -> io::Result<Option<Self>> {
        let pattern = pattern.trim();
        if pattern.is_empty() || pattern.starts_with('#') {
            return Ok(None);
        }
        if let Some(suffix) = pattern
            .strip_prefix("*.")
            .filter(|suffix| !suffix.contains('/'))
        {
            VfsPath::new(format!("file.{suffix}"))?;
            return Ok(Some(Self::Extension(suffix.to_owned())));
        }
        let (value, constructor): (&str, fn(String) -> Self) =
            if let Some(directory) = pattern.strip_suffix('/') {
                (directory, Self::Directory)
            } else {
                (pattern, Self::File)
            };
        VfsPath::new(value)?;
        Ok(Some(constructor(value.to_owned())))
    }

    fn matches(&self, path: &str, directory: bool) -> bool {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        match self {
            Self::Directory(prefix) if prefix.contains('/') => {
                (directory && path == prefix) || relative_to(path, prefix).is_some()
            }
            Self::Directory(name) => {
                let directories = if directory { path } else { parent };
                directories.split('/').any(|part| part == name)
            }
            Self::Extension(suffix) => {
                !directory
                    && dot_suffixes(name).any(|candidate| candidate.eq_ignore_ascii_case(suffix))
            }
            Self::File(file) => !directory && (path == file || name == file),
        }
    }
}

fn relative_to<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    path.strip_prefix(prefix)?.strip_prefix('/')
}
