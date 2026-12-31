use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write as _},
    path::{self, Path, PathBuf},
};

use nara_asset::cook::hash;
use nara_core::fs::{CanonicalPath, FileAccess, SafeDir};

#[cfg(feature = "web-export")]
use super::web;
use super::{
    CookPackLimits, CookPolicy, DeliveryError, DeliveryImporters, DeliveryReport,
    ExportBuildReport, ExportOptions, ExportPlan, ExportTarget, GAME_ARCHIVE, PSO_MANIFEST,
    PSO_MANIFEST_COOKED, SchemaPublication, SharedDdcConfig, assets, build_features,
    check_export_stop, default_importers, open_regular_child, prepare, segments, static_files,
    write_archive,
};
use crate::{
    cargo::{
        BuildError, BuildEvent, BuildRequest, LockfilePolicy, build_interruptible_in_profile,
        cargo_executable, rustc_version, workspace_metadata,
    },
    process::ProjectTrust,
    project::{AuthoringSession, CargoPackage, read_manifest_config},
};

/// Builds and publishes a release for the host or for a static WebGPU site.
/// Both targets use the same Cook pipeline. The destination must not exist.
pub fn export_project_for_target(
    project: &Path,
    output: &Path,
    options: ExportOptions,
    trust: ProjectTrust,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    export_project_for_target_with_importers(
        project,
        output,
        options,
        trust,
        default_importers()?,
        stop,
        emit,
    )
}

/// Exports a host executable or static WebGPU site using the supplied source importers.
pub fn export_project_for_target_with_importers(
    project: &Path,
    output: &Path,
    options: ExportOptions,
    trust: ProjectTrust,
    importers: impl Into<DeliveryImporters>,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    export_project_with_shared_ddc(project, output, options, None, trust, importers, stop, emit)
}

/// Exports with explicit project and delivery pack limits.
pub fn export_project_for_target_with_limits(
    project: &Path,
    output: &Path,
    options: ExportOptions,
    trust: ProjectTrust,
    limits: CookPackLimits,
    mut stop: impl FnMut() -> bool,
    mut emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    export_with_policy(
        project,
        output,
        options,
        CookPolicy {
            limits,
            ..trust.into()
        },
        default_importers()?.into(),
        &mut stop,
        &mut emit,
    )
}

/// Exports a host executable or static WebGPU site with explicit optional L2 Shared DDC.
#[allow(clippy::too_many_arguments)]
pub fn export_project_with_shared_ddc(
    project: &Path,
    output: &Path,
    options: ExportOptions,
    shared_ddc: Option<SharedDdcConfig>,
    trust: ProjectTrust,
    importers: impl Into<DeliveryImporters>,
    mut stop: impl FnMut() -> bool,
    mut emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    export_with_policy(
        project,
        output,
        options,
        CookPolicy {
            shared_ddc,
            ..trust.into()
        },
        importers.into(),
        &mut stop,
        &mut emit,
    )
}

fn export_with_policy(
    project: &Path,
    output: &Path,
    options: ExportOptions,
    policy: CookPolicy,
    importers: DeliveryImporters,
    mut stop: &mut dyn FnMut() -> bool,
    mut emit: &mut dyn FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    let trust = policy.trust;
    let ExportOptions {
        preset,
        target: explicit,
        force,
        lockfile,
    } = options;
    if trust != ProjectTrust::Trusted {
        return Err(DeliveryError::UntrustedProject);
    }
    let (parent, output) = export_destination(output)?;
    let project = CanonicalPath::resolve_existing(project)?;
    check_export_stop(stop)?;
    let config = read_manifest_config(&project)?;
    let plan = ExportPlan::resolve(
        super::delivery_profile(&config)?,
        preset.as_deref(),
        explicit,
    )?;
    let session = AuthoringSession::with_policy(&project, config, importers.importers, trust)?;
    let manifest = session.manifest();
    let profile = super::delivery_profile(manifest)?;
    let target = plan.target;
    let package = CargoPackage::read(&project)?;
    let binary = package.default_binary();
    let features = build_features(&package, binary, &plan.profile.features);
    let request = BuildRequest {
        features: &features,
        lockfile,
        release: true,
        no_default_features: true,
        #[cfg(feature = "web-export")]
        target: (target == ExportTarget::Web).then_some(web::TARGET),
        ..BuildRequest::new(&project, package.name(), binary)
    };
    let temporary = crate::process::private_tempdir_in(&parent, ".nara-export-")?;
    let staging = temporary.path();
    let host_extras = if target == ExportTarget::Host {
        let name = format!("{binary}{}", std::env::consts::EXE_SUFFIX);
        let extras = static_files::extra_bytes(
            &project,
            staging,
            &profile.extra_files,
            OsStr::new(&name),
            stop,
        )?;
        super::archive_io::preflight(staging, extras)?;
        extras
    } else {
        0
    };
    #[cfg(feature = "web-export")]
    let web_page = if target == ExportTarget::Web {
        let title = manifest
            .window
            .as_ref()
            .and_then(|window| window.title.as_deref())
            .unwrap_or(&manifest.project.name);
        let page = web::page_bytes(&project, staging, profile, title, stop)?;
        super::archive_io::preflight(staging, page)?;
        Some((title, page))
    } else {
        None
    };
    let cargo = cargo_executable().map_err(BuildError::Io)?;
    let package_manifest = request.canonical_manifest(&project)?;
    let workspace = workspace_metadata(
        &project,
        &package_manifest,
        &cargo,
        lockfile,
        &mut stop,
        &mut emit,
    )?;
    let lockfile_path = workspace.workspace_root.join("Cargo.lock");
    let locked_hash = (lockfile == LockfilePolicy::Locked)
        .then(|| lockfile_hash(&lockfile_path))
        .transpose()?;
    let toolchain = rustc_version(&project, &mut stop, &mut emit)?;
    #[cfg(feature = "web-export")]
    let bindgen = (target == ExportTarget::Web)
        .then(|| web::preflight(&request, stop, emit))
        .transpose()?;
    let mut cooker = prepare(
        &session,
        Some(&plan),
        CookPolicy {
            lockfile,
            use_import_cache: !force,
            discover_sources: false,
            schema_publication: SchemaPublication::Delivery,
            ..policy
        },
        stop,
        emit,
    )?;
    cooker.contracts = importers.contracts;
    cooker.font_delivery = importers.font_delivery;
    let roots = cooker.resolve_roots(profile, stop)?;
    let pack = cooker.build_pack(&roots.scenes, &roots.assets, stop)?;
    let host_archive = || {
        let boot = segments::boot_products(&pack, &roots.boot_assets);
        pack.standalone_bytes(segments::entry_scene(&roots.scenes), &boot)
    };
    if target == ExportTarget::Host {
        super::archive_io::preflight_export(staging, host_archive()?, host_extras, None)?;
    }
    #[cfg(feature = "web-export")]
    let web_packs = if target == ExportTarget::Web {
        let (title, page) = web_page.expect("validated Web page");
        let packs = segments::web_bytes(&pack, &roots.scenes, &roots.boot_assets, stop)?;
        super::archive_io::preflight_export(staging, packs, page, None)?;
        web::stage_page(&project, staging, profile, title, stop)?;
        Some(segments::export_web(
            &pack,
            &roots.scenes,
            &roots.boot_assets,
            temporary.path(),
            stop,
        )?)
    } else {
        None
    };
    let artifacts = tempfile::tempdir_in(&parent)?;
    let request = BuildRequest {
        artifact_directory: Some(artifacts.path()),
        ..request
    };
    let (executable_name, web_wasm, active_features) = match target {
        ExportTarget::Host => {
            let artifact =
                build_interruptible_in_profile(&request, None, &[], trust, &mut stop, &mut emit)?;
            let executable = open_regular_child(&artifact.executable)?.metadata()?.len();
            let name = artifact
                .executable
                .file_name()
                .ok_or(DeliveryError::InvalidExecutableName)?;
            let extras =
                static_files::extra_bytes(&project, staging, &profile.extra_files, name, stop)?;
            super::archive_io::preflight_export(
                staging,
                host_archive()?,
                extras,
                Some(executable),
            )?;
            let name = stage_executable(&artifact.executable, temporary.path())?;
            static_files::stage_extra_files(
                &project,
                temporary.path(),
                &profile.extra_files,
                &name,
                stop,
            )?;
            (name, None, artifact.features)
        }
        #[cfg(feature = "web-export")]
        ExportTarget::Web => {
            let (wasm, features) = web::stage(
                &request,
                temporary.path(),
                &bindgen.expect("preflight for web export"),
                &workspace.workspace_root,
                trust,
                stop,
                emit,
            )?;
            (web::GAME_WASM.into(), Some(wasm.report(&output)), features)
        }
    };
    let lockfile_blake3 = lockfile_hash(&lockfile_path)?;
    if locked_hash.is_some_and(|expected| expected != lockfile_blake3) {
        return Err(DeliveryError::LockfileChanged(lockfile_path));
    }
    use nara_asset::image::TexturePackageKind;
    let (asset_file, kind, bytes, segmented) = match target {
        ExportTarget::Host => {
            let bytes = stage_host_archive(temporary.path(), &pack, &roots)?;
            (GAME_ARCHIVE, TexturePackageKind::NpakArchive, bytes, None)
        }
        #[cfg(feature = "web-export")]
        ExportTarget::Web => {
            let segmented = web_packs.expect("staged Web packs").report(&output);
            (
                nara_asset::cooked::ASSET_BUILD_MANIFEST,
                TexturePackageKind::WebManifest,
                segmented.bytes,
                Some(segmented),
            )
        }
    };
    check_export_stop(stop)?;
    #[cfg(feature = "web-export")]
    if target == ExportTarget::Web {
        web::prepare_publication(temporary.path())?;
    }
    let digest = nara_core::fs::journal::hash_file(
        &mut SafeDir::open_root(temporary.path())?.open_file(asset_file)?,
    )?;
    publish_export(temporary, &output, stop, || {
        SafeDir::open_root(&parent)?.sync_entries()
    })?;
    let mut report = cooker.report(
        output.join(asset_file),
        kind,
        digest,
        Some(output.join(executable_name)),
        bytes,
        pack.len(),
    );
    report.segmented = segmented;
    report.web_wasm = web_wasm;
    report.build = Some(ExportBuildReport {
        toolchain,
        lockfile_policy: lockfile,
        lockfile_blake3: lockfile_blake3.to_hex().to_string(),
        features: active_features,
    });
    Ok(report)
}

fn stage_executable(executable: &Path, staging: &Path) -> Result<OsString, DeliveryError> {
    let name = executable
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|name| {
            [GAME_ARCHIVE, PSO_MANIFEST, PSO_MANIFEST_COOKED]
                .into_iter()
                .all(|reserved| !name.eq_ignore_ascii_case(reserved))
        })
        .ok_or(DeliveryError::InvalidExecutableName)?;
    let mut source = open_regular_child(executable)?;
    let directory = SafeDir::open_root(staging)?;
    super::archive_io::preflight(
        staging,
        super::archive_io::allocation(source.metadata()?.len()),
    )?;
    let mut staged = directory.stage_file(true)?;
    io::copy(&mut source, staged.file())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = source.metadata()?.permissions().mode() & 0o777;
        staged
            .file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
    }
    staged.file().sync_all()?;
    staged.publish(name, false)?;
    Ok(name.into())
}

fn stage_host_archive(
    staging: &Path,
    pack: &assets::Pack,
    roots: &assets::DeliveryRoots,
) -> Result<u64, DeliveryError> {
    let directory = SafeDir::open_root(staging)?;
    let boot = segments::boot_products(pack, &roots.boot_assets);
    let entry = segments::entry_scene(&roots.scenes);
    super::archive_io::preflight(staging, pack.standalone_bytes(entry, &boot)?)?;
    let archive = directory.open_file_with(GAME_ARCHIVE, FileAccess::PublicStage)?;
    for (name, bytes) in pack.pso_files() {
        let mut file = directory.open_file_with(name, FileAccess::PublicStage)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    let bytes = write_archive(
        pack,
        entry,
        &boot,
        &archive,
        assets::ArchiveKind::Standalone,
    )?;
    directory.sync_entries()?;
    Ok(bytes)
}

fn export_destination(output: &Path) -> Result<(CanonicalPath, PathBuf), DeliveryError> {
    let output = path::absolute(output)?;
    let invalid_destination = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an export directory name",
        )
    };
    let name = output.file_name().ok_or_else(invalid_destination)?;
    let parent = output.parent().ok_or_else(invalid_destination)?;
    let parent = CanonicalPath::resolve_existing(parent)?;
    let output = parent.join_portable(name);
    ensure_new_destination(&output)?;
    Ok((parent, output))
}

fn lockfile_hash(path: &Path) -> Result<hash::Hash, DeliveryError> {
    match open_regular_child(path) {
        Ok(file) => Ok(hash::Hasher::new().update_reader(file)?.finalize()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(DeliveryError::MissingLockfile(path.to_owned()))
        }
        Err(error) => Err(error.into()),
    }
}

fn ensure_new_destination(output: &Path) -> Result<(), DeliveryError> {
    match fs::symlink_metadata(output) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => Err(DeliveryError::DestinationExists(output.to_owned())),
    }
}

fn publish_export(
    temporary: tempfile::TempDir,
    output: &Path,
    stop: &mut dyn FnMut() -> bool,
    sync_parent: impl FnOnce() -> io::Result<()>,
) -> Result<(), DeliveryError> {
    check_export_stop(stop)?;
    nara_core::fs::publish_dir_noreplace(temporary.path(), output).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists || fs::symlink_metadata(output).is_ok() {
            DeliveryError::DestinationExists(output.to_owned())
        } else {
            error.into()
        }
    })?;
    // The rename transferred ownership. Disarm cleanup of the old name before syncing.
    drop(temporary.keep());
    sync_parent().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "export already published at '{}', but parent directory sync failed: {error}",
                output.display()
            ),
        )
    })?;
    Ok(())
}

#[test]
fn export_commit_distinguishes_cancellation_from_failed_parent_sync() {
    let root = tempfile::tempdir().unwrap();
    let output = root.path().join("web");
    let stage = || {
        let temp = tempfile::tempdir_in(root.path()).unwrap();
        fs::write(temp.path().join("index.html"), b"complete").unwrap();
        temp
    };
    assert!(matches!(
        publish_export(stage(), &output, &mut || true, || panic!()),
        Err(DeliveryError::ExportInterrupted)
    ));
    assert!(!output.exists());
    let err = publish_export(stage(), &output, &mut || false, || {
        Err(io::Error::other("injected failure"))
    })
    .unwrap_err();
    assert!(err.to_string().contains("already published"));
    assert_eq!(fs::read(output.join("index.html")).unwrap(), b"complete");
}

#[test]
fn staging_an_executable_never_replaces_an_existing_entry() {
    let root = tempfile::tempdir().unwrap();
    let stage = tempfile::tempdir_in(root.path()).unwrap();
    let source = root.path().join("game");
    fs::write(&source, b"first").unwrap();
    stage_executable(&source, stage.path()).unwrap();
    fs::write(&source, b"second").unwrap();
    assert!(stage_executable(&source, stage.path()).is_err());
    assert_eq!(fs::read(stage.path().join("game")).unwrap(), b"first");
    assert_eq!(fs::read_dir(stage.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn export_rejects_linked_inputs_and_dangling_destinations() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let stage = tempfile::tempdir_in(root.path()).unwrap();
    let source = root.path().join("source");
    let lock = root.path().join("Cargo.lock");
    assert!(matches!(
        lockfile_hash(&lock),
        Err(DeliveryError::MissingLockfile(_))
    ));
    fs::write(&source, b"outside").unwrap();
    symlink(&source, &lock).unwrap();
    assert!(matches!(lockfile_hash(&lock), Err(DeliveryError::Io(_))));
    assert!(stage_executable(&lock, stage.path()).is_err());
    assert_eq!(fs::read_dir(stage.path()).unwrap().count(), 0);
    fs::remove_file(source).unwrap();
    assert!(matches!(
        export_destination(&lock),
        Err(DeliveryError::DestinationExists(_))
    ));
}

#[test]
fn executable_quota_rejection_creates_no_partial_output() {
    let root = tempfile::tempdir().unwrap();
    let stage = tempfile::tempdir_in(root.path()).unwrap();
    let source = root.path().join("game");
    fs::write(&source, b"game").unwrap();
    super::archive_io::SPACE_LIMIT.set(Some(3));
    let result = stage_executable(&source, stage.path());
    super::archive_io::SPACE_LIMIT.set(None);
    assert!(matches!(
        result,
        Err(DeliveryError::InsufficientSpace {
            required_bytes: 65536,
            ..
        })
    ));
    assert_eq!(fs::read_dir(stage.path()).unwrap().count(), 0);
}
