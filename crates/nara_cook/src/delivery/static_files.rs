use std::{
    collections::{BTreeMap, btree_map::Entry},
    ffi::OsStr,
    fs,
    io::{self, BufRead as _, Write as _},
    path::{Path, PathBuf},
};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};

use nara_asset::source::SourceDirectory;

#[cfg(feature = "web-export")]
use nara_manifest::is_static_path;
use nara_manifest::{extra_file_key, is_desktop_static_path};

use super::{DeliveryError, GAME_ARCHIVE, PSO_MANIFEST, PSO_MANIFEST_COOKED, check_export_stop};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
pub(super) enum StaticFiles {
    #[cfg(feature = "web-export")]
    Web,
    Desktop,
}

pub(super) enum Output<'a> {
    Measure(&'a mut u64),
    Stage,
}

impl Output<'_> {
    pub(super) fn entry(
        &mut self,
        kind: StaticFiles,
        source: Option<fs::File>,
        input: &Path,
        destination: &Path,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<(), DeliveryError> {
        match self {
            Self::Measure(total) => {
                let len = match source {
                    Some(file) => file.metadata()?.len(),
                    None => 0,
                };
                **total = total.saturating_add(super::archive_io::allocation(len));
                Ok(())
            }
            Self::Stage => match source {
                Some(file) => kind.copy_file(file, input, destination, stop),
                None => kind.create_dir(input, destination),
            },
        }
    }
}

pub(super) fn stage_extra_files(
    project: &Path,
    staging: &Path,
    entries: &[String],
    executable: &OsStr,
    stop: &mut dyn FnMut() -> bool,
) -> Result<(), DeliveryError> {
    extra_files(
        project,
        staging,
        entries,
        executable,
        stop,
        &mut Output::Stage,
    )
}

pub(super) fn extra_bytes(
    project: &Path,
    staging: &Path,
    entries: &[String],
    executable: &OsStr,
    stop: &mut dyn FnMut() -> bool,
) -> Result<u64, DeliveryError> {
    let mut bytes = 0;
    let mut pass = Output::Measure(&mut bytes);
    extra_files(project, staging, entries, executable, stop, &mut pass)?;
    Ok(bytes)
}

fn extra_files(
    project: &Path,
    staging: &Path,
    entries: &[String],
    executable: &OsStr,
    stop: &mut dyn FnMut() -> bool,
    pass: &mut Output<'_>,
) -> Result<(), DeliveryError> {
    if entries.is_empty() {
        return Ok(());
    }
    check_export_stop(stop)?;
    let kind = StaticFiles::Desktop;
    let mut reserved = [GAME_ARCHIVE, PSO_MANIFEST, PSO_MANIFEST_COOKED]
        .map(extra_file_key)
        .to_vec();
    reserved.extend(executable.to_str().map(extra_file_key));
    let mut root = SourceDirectory::open_root(project).map_err(|error| kind.io(project, error))?;
    let children = selected_children(
        &mut root,
        project,
        entries.iter().map(String::as_str),
        &reserved,
        stop,
    )?;
    let mut pending = vec![(root, PathBuf::new(), children.into_iter())];
    while let Some((parent, relative, children)) = pending.last_mut() {
        let Some(SelectedChild {
            name,
            is_dir,
            descendants,
        }) = children.next()
        else {
            pending.pop();
            continue;
        };
        check_export_stop(stop)?;
        let path = relative.join(name);
        let input = project.join(&path);
        let destination = staging.join(&path);
        if is_dir || !descendants.is_empty() {
            let mut source = parent
                .open_dir(name)
                .map_err(|error| kind.io(&input, error))?;
            if descendants.is_empty() {
                kind.ensure_outside(&source, &input, staging)?;
                pass.entry(kind, None, &input, &destination, stop)?;
                kind.walk_directory(
                    source,
                    &input,
                    &destination,
                    &[],
                    stop,
                    |file, from, to, stop| pass.entry(kind, file, from, to, stop),
                )?;
            } else {
                let children = selected_children(&mut source, &input, descendants, &[], stop)?;
                pass.entry(kind, None, &input, &destination, stop)?;
                pending.push((source, path, children.into_iter()));
            }
        } else {
            let file = parent
                .open_file(name)
                .map_err(|error| kind.io(&input, error))?;
            pass.entry(kind, Some(file), &input, &destination, stop)?;
        }
    }
    Ok(())
}

type ExtraFileGroups<'a> = BTreeMap<String, (&'a str, Vec<&'a str>)>;

struct SelectedChild<'a> {
    name: &'a str,
    is_dir: bool,
    descendants: Vec<&'a str>,
}

fn selected_children<'a>(
    directory: &mut SourceDirectory,
    path: &Path,
    entries: impl IntoIterator<Item = &'a str>,
    reserved: &[String],
    stop: &mut dyn FnMut() -> bool,
) -> Result<Vec<SelectedChild<'a>>, DeliveryError> {
    let kind = StaticFiles::Desktop;
    let mut groups = ExtraFileGroups::new();
    // The manifest guarantees disjoint entries with consistent casing for shared ancestors.
    for entry in entries {
        check_export_stop(stop)?;
        let (name, descendant) = entry
            .split_once('/')
            .map_or((entry, None), |(name, rest)| (name, Some(rest)));
        let key = extra_file_key(name);
        if reserved.contains(&key) {
            return Err(kind.invalid(
                &path.join(entry),
                "the name is reserved for the engine bundle",
            ));
        }
        let (_, descendants) = groups.entry(key).or_insert_with(|| (name, Vec::new()));
        descendants.extend(descendant);
    }
    let mut observed = kind.children(directory, path, &[], Some(&groups), stop)?;
    let mut selected = Vec::with_capacity(groups.len());
    for (key, (name, descendants)) in groups {
        check_export_stop(stop)?;
        let Some((_, is_dir)) = observed.remove(&key).filter(|(actual, _)| actual == name) else {
            return Err(kind.io(
                &path.join(name),
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "entry not found with the specified letter casing",
                ),
            ));
        };
        selected.push(SelectedChild {
            name,
            is_dir,
            descendants,
        });
    }
    Ok(selected)
}

impl StaticFiles {
    pub(super) fn ensure_outside(
        self,
        directory: &SourceDirectory,
        input: &Path,
        staging: &Path,
    ) -> Result<(), DeliveryError> {
        if directory
            .contains_directory(staging)
            .map_err(|error| self.io(input, error))?
        {
            let message = match self {
                #[cfg(feature = "web-export")]
                Self::Web => "choose an export destination outside web_static_dir",
                Self::Desktop => "choose an export destination outside every extra_files directory",
            };
            return Err(self.invalid(input, message));
        }
        Ok(())
    }

    pub(super) fn walk_directory(
        self,
        mut directory: SourceDirectory,
        input: &Path,
        output: &Path,
        reserved: &[&str],
        stop: &mut dyn FnMut() -> bool,
        mut visit: impl FnMut(
            Option<fs::File>,
            &Path,
            &Path,
            &mut dyn FnMut() -> bool,
        ) -> Result<(), DeliveryError>,
    ) -> Result<(), DeliveryError> {
        let children = self.children(&mut directory, input, reserved, None, stop)?;
        let mut pending = vec![(directory, PathBuf::new(), children.into_values())];
        while let Some((parent, relative, children)) = pending.last_mut() {
            let Some((name, is_dir)) = children.next() else {
                pending.pop();
                continue;
            };
            check_export_stop(stop)?;
            let path = relative.join(&name);
            let source = input.join(&path);
            let destination = output.join(&path);
            if is_dir {
                let mut child = parent
                    .open_dir(&name)
                    .map_err(|error| self.io(&source, error))?;
                if matches!(self, Self::Desktop) {
                    self.ensure_outside(&child, &source, output)?;
                }
                let children = self.children(&mut child, &source, &[], None, stop)?;
                visit(None, &source, &destination, stop)?;
                pending.push((child, path, children.into_values()));
            } else {
                let file = parent
                    .open_file(&name)
                    .map_err(|error| self.io(&source, error))?;
                visit(Some(file), &source, &destination, stop)?;
            }
        }
        Ok(())
    }

    fn children(
        self,
        directory: &mut SourceDirectory,
        path: &Path,
        reserved: &[&str],
        selected: Option<&ExtraFileGroups<'_>>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<BTreeMap<String, (String, bool)>, DeliveryError> {
        check_export_stop(stop)?;
        let mut children = BTreeMap::new();
        // Report the same first invalid name or case collision on every filesystem.
        let mut entries = directory.read_dir().map_err(|error| self.io(path, error))?;
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        for entry in entries {
            check_export_stop(stop)?;
            let invalid_name = |path: &Path| {
                let message = match self {
                    #[cfg(feature = "web-export")]
                    Self::Web => "use a portable name without a leading dot",
                    Self::Desktop => "use a portable name without whitespace or a leading dot",
                };
                self.invalid(path, message)
            };
            let name = match entry.name.into_string() {
                Ok(name) => name,
                Err(_) if selected.is_some() => continue,
                Err(name) => return Err(invalid_name(&path.join(name))),
            };
            let key = match self {
                #[cfg(feature = "web-export")]
                Self::Web => name.to_lowercase(),
                Self::Desktop => extra_file_key(&name),
            };
            if selected.is_some_and(|groups| !groups.contains_key(&key)) {
                continue;
            }
            let valid_name = match self {
                #[cfg(feature = "web-export")]
                Self::Web => is_static_path(&name),
                Self::Desktop => is_desktop_static_path(&name),
            };
            if !valid_name {
                return Err(invalid_name(&path.join(&name)));
            }
            if reserved.contains(&key.as_str()) {
                return Err(self.invalid(
                    &path.join(&name),
                    "the name is reserved for the engine bundle",
                ));
            }
            match children.entry(key) {
                Entry::Vacant(child) => child.insert((name, entry.is_dir)),
                Entry::Occupied(child) => {
                    let (first, _) = child.get();
                    return Err(self.case_collision(&path.join(&name), first, &name));
                }
            };
        }
        Ok(children)
    }

    fn create_dir(self, input: &Path, destination: &Path) -> Result<(), DeliveryError> {
        #[cfg(unix)]
        if matches!(self, Self::Desktop) {
            return fs::DirBuilder::new()
                .mode(0o700)
                .create(destination)
                .map_err(|error| self.io(input, error));
        }
        fs::create_dir(destination).map_err(|error| self.io(input, error))
    }

    pub(super) fn copy_file(
        self,
        source: fs::File,
        input: &Path,
        destination: &Path,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<(), DeliveryError> {
        check_export_stop(stop)?;
        super::archive_io::preflight(
            destination,
            super::archive_io::allocation(source.metadata()?.len()),
        )?;
        let mut reader = io::BufReader::with_capacity(64 * 1024, source);
        let mut output =
            fs::File::create_new(destination).map_err(|error| self.io(input, error))?;
        loop {
            check_export_stop(stop)?;
            let chunk = reader.fill_buf().map_err(|error| self.io(input, error))?;
            if chunk.is_empty() {
                break;
            }
            output
                .write_all(chunk)
                .map_err(|error| self.io(input, error))?;
            let count = chunk.len();
            reader.consume(count);
        }
        #[cfg(unix)]
        if matches!(self, Self::Desktop) {
            let mode = reader
                .get_ref()
                .metadata()
                .map_err(|error| self.io(input, error))?
                .permissions()
                .mode();
            let execute = mode & 0o111;
            if execute != 0 {
                let mut permissions = output
                    .metadata()
                    .map_err(|error| self.io(input, error))?
                    .permissions();
                permissions.set_mode(permissions.mode() | execute);
                output
                    .set_permissions(permissions)
                    .map_err(|error| self.io(input, error))?;
            }
        }
        output.sync_all().map_err(|error| self.io(input, error))
    }

    pub(super) fn io(self, path: &Path, source: io::Error) -> DeliveryError {
        let path = path.to_owned();
        match self {
            #[cfg(feature = "web-export")]
            Self::Web => DeliveryError::WebStatic { path, source },
            Self::Desktop => DeliveryError::ExtraFile { path, source },
        }
    }

    fn invalid(self, path: &Path, message: impl Into<String>) -> DeliveryError {
        self.io(
            path,
            io::Error::new(io::ErrorKind::InvalidInput, message.into()),
        )
    }

    fn case_collision(self, path: &Path, first: &str, second: &str) -> DeliveryError {
        self.invalid(
            path,
            format!("sibling entries '{first}' and '{second}' collide when ignoring case"),
        )
    }
}
