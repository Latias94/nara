use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OsCacheKind {
    SharedNic1,
    GpuNplc,
}

pub(super) enum OsCacheFileMatch {
    Owned,
    OwnedStaging,
    Unowned,
}

fn is_lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn is_nic1_bundle_filename(name: &str) -> bool {
    name.strip_prefix("bundle-")
        .and_then(|rest| rest.strip_suffix(".bin"))
        .is_some_and(|hex| hex.len() == 64 && is_lower_hex(hex))
}

fn is_nic1_staging_filename(name: &str) -> bool {
    name.strip_prefix(".nara-cache-")
        .is_some_and(|suffix| suffix.len() == 32 && is_lower_hex(suffix))
}

fn is_safe_dir_staging_filename(name: &str) -> bool {
    name.strip_prefix(".stage-")
        .is_some_and(|suffix| suffix.len() == 32 && is_lower_hex(suffix))
}

fn is_ephemeral_tmp_filename(name: &str) -> bool {
    name.strip_suffix(".tmp")
        .is_some_and(|stem| stem.len() == 8 && is_lower_hex(stem))
}

fn has_magic(file: &mut File, magic: &[u8; 4]) -> io::Result<bool> {
    use std::io::Read as _;
    let mut header = [0u8; 4];
    match file.read_exact(&mut header) {
        Ok(()) => Ok(&header == magic),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) fn classify_os_cache_file(
    kind: OsCacheKind,
    name: &str,
    file: &mut File,
) -> io::Result<OsCacheFileMatch> {
    match kind {
        OsCacheKind::SharedNic1 => {
            if is_nic1_bundle_filename(name) && has_magic(file, b"NIC1")? {
                Ok(OsCacheFileMatch::Owned)
            } else if is_nic1_staging_filename(name) {
                Ok(OsCacheFileMatch::OwnedStaging)
            } else {
                Ok(OsCacheFileMatch::Unowned)
            }
        }
        OsCacheKind::GpuNplc => {
            if name.ends_with(".nplc") && has_magic(file, b"NPLC")? {
                Ok(OsCacheFileMatch::Owned)
            } else if name.ends_with(".nplc.tmp")
                || is_safe_dir_staging_filename(name)
                || ((name.starts_with(".stage-") || is_ephemeral_tmp_filename(name))
                    && has_magic(file, b"NPLC")?)
            {
                Ok(OsCacheFileMatch::OwnedStaging)
            } else {
                Ok(OsCacheFileMatch::Unowned)
            }
        }
    }
}
