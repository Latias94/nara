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
        let mut decision = last_match(&self.project, path, directory);
        for (root, rules) in &self.roots {
            if let Some(relative) = relative_to(path, root.as_str()) {
                decision = last_match(rules, relative, directory).or(decision);
            }
        }
        decision.unwrap_or(false)
    }

    pub(crate) fn has_exceptions(&self) -> bool {
        self.project
            .iter()
            .chain(self.roots.iter().flat_map(|(_, rules)| rules))
            .any(|rule| rule.negated)
    }
}

fn last_match(rules: &[IgnorePattern], path: &str, directory: bool) -> Option<bool> {
    rules
        .iter()
        .rev()
        .find(|rule| rule.matches(path, directory))
        .map(|rule| !rule.negated)
}

#[derive(Debug)]
struct IgnorePattern {
    negated: bool,
    directory: bool,
    parts: Vec<String>,
}

impl IgnorePattern {
    fn parse(pattern: &str) -> io::Result<Option<Self>> {
        let pattern = pattern.trim();
        if pattern.is_empty() || pattern.starts_with('#') {
            return Ok(None);
        }
        let (negated, pattern) = pattern
            .strip_prefix('!')
            .map_or((false, pattern), |pattern| (true, pattern));
        let directory = pattern.ends_with('/');
        let pattern = pattern.strip_suffix('/').unwrap_or(pattern);
        VfsPath::new(pattern.replace(['*', '?'], "x"))?;
        Ok(Some(Self {
            negated,
            directory,
            parts: pattern.split('/').map(str::to_owned).collect(),
        }))
    }

    fn matches(&self, path: &str, directory: bool) -> bool {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        if self.directory {
            let directories = if directory { path } else { parent };
            let parts: Vec<_> = directories
                .split('/')
                .filter(|part| !part.is_empty())
                .collect();
            if let [pattern] = self.parts.as_slice() {
                return parts.iter().any(|part| segment_matches(pattern, part));
            }
            return (1..=parts.len()).any(|length| path_matches(&self.parts, &parts[..length]));
        }
        if directory {
            return false;
        }
        if let [pattern] = self.parts.as_slice() {
            if let Some(suffix) = pattern
                .strip_prefix("*.")
                .filter(|suffix| !suffix.contains(['*', '?']))
            {
                return dot_suffixes(name).any(|candidate| candidate.eq_ignore_ascii_case(suffix));
            }
            return segment_matches(pattern, name);
        }
        path_matches(&self.parts, &path.split('/').collect::<Vec<_>>())
    }
}

fn segment_matches(mut pattern: &str, mut name: &str) -> bool {
    let mut star = None;
    while let Some(character) = name.chars().next() {
        if let Some(rest) = pattern.strip_prefix('*') {
            pattern = rest;
            star = Some((rest, name));
        } else if let Some(token) = pattern
            .chars()
            .next()
            .filter(|&token| token == '?' || token == character)
        {
            pattern = &pattern[token.len_utf8()..];
            name = &name[character.len_utf8()..];
        } else if let Some((rest, tail)) = star
            && let Some(skipped) = tail.chars().next()
        {
            name = &tail[skipped.len_utf8()..];
            pattern = rest;
            star = Some((rest, name));
        } else {
            return false;
        }
    }
    pattern.bytes().all(|byte| byte == b'*')
}

fn path_matches(mut pattern: &[String], mut path: &[&str]) -> bool {
    let mut recursive: Option<(&[String], &[&str])> = None;
    while let Some((name, tail)) = path.split_first() {
        if let Some((part, rest)) = pattern.split_first() {
            if part == "**" {
                recursive = Some((rest, path));
                pattern = rest;
                continue;
            }
            if segment_matches(part, name) {
                pattern = rest;
                path = tail;
                continue;
            }
        }
        let Some((rest, [_, tail @ ..])) = recursive else {
            return false;
        };
        recursive = Some((rest, tail));
        pattern = rest;
        path = tail;
    }
    pattern.iter().all(|part| part == "**")
}

fn relative_to<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    path.strip_prefix(prefix)?.strip_prefix('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_are_segment_aware_and_last_match_wins() {
        let rules = IgnoreRules::new(&AssetScanOptions {
            ignore_patterns: [
                "dir/*.ext",
                "**/tmp?.png",
                "*_wip.png",
                "raw/",
                "!**/raw/keep_wip.png",
                "*.blend",
            ]
            .map(str::to_owned)
            .into(),
        })
        .unwrap();
        for path in [
            "dir/something.ext",
            "tmpé.png",
            "a/b/tmp1.png",
            "a/idea_wip.png",
            "raw/a/else.png",
            "a/model.BLEND",
        ] {
            assert!(rules.matches(path, false), "{path}");
        }
        for path in [
            "a/dir/something.ext",
            "dir/a/b.ext",
            "tmp12.png",
            "raw/keep_wip.png",
            "a/raw/keep_wip.png",
        ] {
            assert!(!rules.matches(path, false), "{path}");
        }
    }
}
